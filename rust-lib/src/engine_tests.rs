//! Tests of the engine's calls (src/engine.rs).
//!
//! The files in testdata/ are tiny tones (left 440 Hz, right 660 Hz, or 440 Hz mono, at half scale)
//! made with ffmpeg 8 from its lavfi "aevalsrc" source, e.g.
//!   ffmpeg -f lavfi -i "aevalsrc=0.5*sin(2*PI*440*t)|0.5*sin(2*PI*660*t):s=48000:d=0.3" -c:a flac -sample_fmt s16 tone48k-stereo.flac
//! (mp3: libmp3lame 64k / mono 22050 Hz 32k; opus, aac and m4a only to be refused). The ogg file is
//! libvorbis through libsndfile (Python soundfile), because ffmpeg's own Vorbis encoder garbles the
//! second channel.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

const FLAC48: &[u8] = include_bytes!("../testdata/tone48k-stereo.flac");
const MP3_44: &[u8] = include_bytes!("../testdata/tone44k-stereo.mp3");
const MP3_22: &[u8] = include_bytes!("../testdata/tone22k-mono.mp3");
const OGG44: &[u8] = include_bytes!("../testdata/tone44k-stereo.ogg");
const OPUS: &[u8] = include_bytes!("../testdata/tone.opus");
const AAC: &[u8] = include_bytes!("../testdata/tone.aac");
const M4A: &[u8] = include_bytes!("../testdata/tone.m4a");
// From the fuzz harness (fuzz/): 16 FLAC frames of 8-channel silence, 65535 samples each (34 bytes a
// frame), behind a STREAMINFO without a length; an Ogg Vorbis file whose second comment claims
// 1329811013 bytes; a FLAC file whose seeks divided by zero in dr_flac.
const FLAC_SILENT: &[u8] = include_bytes!("../testdata/flac-silent-8ch-16frames.flac");
const OGG_COMMENT: &[u8] = include_bytes!("../testdata/vorbis-huge-comment.ogg");
const FLAC_SEEK: &[u8] = include_bytes!("../testdata/flac-seek-ratio.flac");
// From the fuzz harness too: a damaged Ogg Vorbis file whose seeks reached an assert in stb_vorbis.
const OGG_SEEK: &[u8] = include_bytes!("../testdata/vorbis-seek-assert.ogg");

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

/// begin2 + the bytes in parts + end.
fn upload2(e: &mut Engine, id: &str, rate: &str, ch: &str, fmt: &str, bytes: &[u8]) -> Value {
    assert_eq!(e.begin2(id, rate, ch, fmt), json!({"ok": true}));
    for part in bytes.chunks(196_608) {
        assert_eq!(e.append(id, &b64::encode(part))["ok"], true);
    }
    e.end(id)
}

/// beginFile + the file in parts (of `part` bytes) + end.
fn upload_file(e: &mut Engine, id: &str, file: &[u8], part: usize) -> Value {
    assert_eq!(e.begin_file(id), json!({"ok": true}));
    for p in file.chunks(part.max(1)) {
        let r = e.append(id, &b64::encode(p));
        assert_eq!(r["ok"], true, "{r}");
    }
    e.end(id)
}

fn manual() -> (Engine, Arc<AtomicU64>) {
    let t = Arc::new(AtomicU64::new(0));
    (Engine::with_clock(Mode::Detached, Clock::Manual(Arc::clone(&t))), t)
}

fn at_rate(rate: u32) -> Engine {
    Engine::detached_at(rate, Clock::Manual(Arc::new(AtomicU64::new(0))))
}

/// `frames` stereo frames of the mix.
fn render(e: &Engine, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * 2];
    e.render(&mut out, 2);
    out
}

fn left(v: &[f32]) -> Vec<f32> {
    v.iter().step_by(2).copied().collect()
}

fn right(v: &[f32]) -> Vec<f32> {
    v.iter().skip(1).step_by(2).copied().collect()
}

/// A WAV file: `bits` 16 or 24 (PCM) or 32 (float), interleaved samples in -1..1.
fn wav(rate: u32, channels: u16, bits: u16, samples: &[f32]) -> Vec<u8> {
    let bps = (bits / 8) as u32;
    let data_len = samples.len() as u32 * bps;
    let mut v = Vec::new();
    v.extend(b"RIFF");
    v.extend((36 + data_len).to_le_bytes());
    v.extend(b"WAVEfmt ");
    v.extend(16u32.to_le_bytes());
    v.extend((if bits == 32 { 3u16 } else { 1u16 }).to_le_bytes());
    v.extend(channels.to_le_bytes());
    v.extend(rate.to_le_bytes());
    v.extend((rate * channels as u32 * bps).to_le_bytes());
    v.extend((channels * bits / 8).to_le_bytes());
    v.extend(bits.to_le_bytes());
    v.extend(b"data");
    v.extend(data_len.to_le_bytes());
    for &x in samples {
        match bits {
            16 => v.extend(((x * 32767.0).round() as i16).to_le_bytes()),
            24 => v.extend(&((x * 8_388_607.0).round() as i32).to_le_bytes()[..3]),
            _ => v.extend(x.to_le_bytes()),
        }
    }
    v
}

fn sine(rate: u32, f: f64, seconds: f64, amp: f64) -> Vec<f32> {
    let n = (rate as f64 * seconds) as usize;
    (0..n).map(|i| (amp * (2.0 * std::f64::consts::PI * f * i as f64 / rate as f64).sin()) as f32).collect()
}

/// The frequency of a tone from its rising zero crossings (with hysteresis, so codec noise near
/// zero does not count twice).
fn frequency(x: &[f32], rate: u32) -> f64 {
    let mut ups = Vec::new();
    let mut low = false;
    for i in 1..x.len() {
        if x[i] < -0.1 {
            low = true;
        } else if low && x[i] > 0.1 {
            low = false;
            ups.push(i);
        }
    }
    if ups.len() < 2 {
        return 0.0;
    }
    (ups.len() - 1) as f64 * rate as f64 / (ups[ups.len() - 1] - ups[0]) as f64
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// Fits a sine at `f` (least squares) and returns (its amplitude, everything else in dB below it).
fn tone_and_rest(x: &[f32], rate: f64, f: f64) -> (f64, f64) {
    let w = 2.0 * std::f64::consts::PI * f / rate;
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        let (sn, cs) = (w * i as f64).sin_cos();
        ss += sn * sn;
        cc += cs * cs;
        sc += sn * cs;
        xs += v as f64 * sn;
        xc += v as f64 * cs;
    }
    let det = ss * cc - sc * sc;
    let a = (xs * cc - xc * sc) / det;
    let b = (xc * ss - xs * sc) / det;
    let mut rest = 0.0;
    for (i, &v) in x.iter().enumerate() {
        let (sn, cs) = (w * i as f64).sin_cos();
        let r = v as f64 - a * sn - b * cs;
        rest += r * r;
    }
    let amp = (a * a + b * b).sqrt();
    let rest_rms = (rest / x.len() as f64).sqrt();
    (amp, 20.0 * (rest_rms / (amp / 2f64.sqrt())).log10())
}

/// The level of frequency `f` in `x` (a Goertzel bin), in dB relative to amplitude `amp`.
fn level_db(x: &[f32], rate: f64, f: f64, amp: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * f / rate;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        let (sn, cs) = (w * i as f64).sin_cos();
        re += v as f64 * cs;
        im += v as f64 * sn;
    }
    let a = 2.0 * (re * re + im * im).sqrt() / x.len() as f64;
    20.0 * (a.max(1e-20) / amp).log10()
}

// ---------------------------------------------------------------- 0.1 behaviour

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
    assert_eq!(r, json!({"ok": true, "samples": "1000"}));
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
        assert_eq!(e.begin2(id, "22050", "1", "s16")["why"], "bad id");
        assert_eq!(e.begin_file(id)["why"], "bad id");
        assert_eq!(e.append(id, "AAAA")["why"], "bad id");
        assert_eq!(e.end(id)["why"], "bad id");
        assert_eq!(e.play(id, "1")["why"], "bad id");
        assert_eq!(e.song(id, "1")["why"], "bad id");
        assert_eq!(e.track(id, "1")["why"], "bad id");
    }
    for rate in ["", "7999", "192001", "22050.0", "-8000", " 8000", "abc", "1e4", "080000", "0192000", "4294967296"] {
        assert_eq!(e.begin("a:x", rate), json!({"ok": false, "why": "bad rate (8000 to 192000)"}), "rate {rate:?}");
    }
    for rate in ["8000", "22050", "44100", "48000", "48001", "96000", "192000"] {
        assert_eq!(e.begin("a:x", rate)["ok"], true, "rate {rate:?}");
    }
    for ch in ["", "0", "3", "01", "two", " 1"] {
        assert_eq!(e.begin2("a:x", "8000", ch, "s16"), json!({"ok": false, "why": "bad channels (1 or 2)"}));
    }
    for fmt in ["", "S16", "s8", "u8", "f64", "pcm", "s32"] {
        assert_eq!(e.begin2("a:x", "8000", "1", fmt), json!({"ok": false, "why": "bad format (s16, s24 or f32)"}));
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
        assert_eq!(e.track("a:x", l)["why"], "bad loop (1 or 0)", "loop {l:?}");
    }
    for c in ["", "A", "a:x", "a b", "seventeen_chars_x"] {
        for r in [
            e.stop_song(c),
            e.volume(c, "1"),
            e.alive(c),
            e.stop_all(c),
            e.unload(c),
            e.stop_track(c),
            e.pause(c),
            e.resume(c),
            e.seek(c, "1"),
            e.position(c),
        ] {
            assert_eq!(r, json!({"ok": false, "why": "bad client"}), "client {c:?}");
        }
    }
    for sec in ["", "-1", "1e3", "inf", "NaN", "1,5", " 1", "1.2.3", "."] {
        upload(&mut e, "a:t", "8000", &[1, 2, 3]);
        e.track("a:t", "0");
        assert_eq!(e.seek("a", sec), json!({"ok": false, "why": "bad seconds (0 or more)"}), "{sec:?}");
    }
    assert_eq!(e.play("a:missing", "1")["why"], "no such sound");
    for r in [e.pause("b"), e.resume("b"), e.seek("b", "1"), e.position("b")] {
        assert_eq!(r, json!({"ok": false, "why": "no track"}));
    }
    assert_eq!(e.stop_track("b"), json!({"ok": true}), "stopping nothing is fine");
}

#[test]
fn length_limit_per_sound() {
    // 10 minutes at the sound's own rate (0.1: 48 s)
    let (mut e, _) = manual();
    e.begin("a:x", "8000");
    let chunk = vec![0i16; 98_304];
    let part = pcm_part(&chunk);
    let max = 600 * 8000;
    let mut n = 0;
    while n + chunk.len() <= max {
        assert_eq!(e.append("a:x", &part)["ok"], true);
        n += chunk.len();
    }
    assert_eq!(e.append("a:x", &pcm_part(&vec![0; max - n]))["ok"], true);
    assert_eq!(s(&e.status(), "loadedSamples"), max.to_string());
    assert_eq!(e.append("a:x", &pcm_part(&[0]))["why"], "sound too long (at most 10 minutes at its rate)");
    assert_eq!(s(&e.end("a:x"), "samples"), max.to_string(), "the refused part changed nothing");
    // stereo: 10 minutes is twice the samples
    e.begin2("a:y", "8000", "2", "s16");
    let r = e.append("a:y", &pcm_part(&vec![0; 98_304]));
    assert_eq!(r["ok"], true);
}

#[test]
fn total_limit() {
    let (mut e, _) = manual();
    let limit = 4 * 98_304 + 1000;
    e.set_limits(Limits { loaded: limit, ..Limits::default() });
    let part = pcm_part(&vec![7i16; 98_304]);
    let mut loaded = 0usize;
    let mut refused = None;
    'outer: for n in 0..8 {
        let id = format!("c{n}:song");
        e.begin(&id, "48000");
        for _ in 0..3 {
            let r = e.append(&id, &part);
            if r["ok"] != true {
                refused = Some(r);
                break 'outer;
            }
            loaded += 98_304;
        }
    }
    let r = refused.expect("refused past the limit");
    assert_eq!(r["why"], format!("too much loaded ({limit} samples in all)"));
    assert_eq!(loaded, 4 * 98_304);
    assert_eq!(s(&e.status(), "loadedSamples"), loaded.to_string());
    // freeing a client makes room again
    let freed: usize = s(&e.unload("c0"), "freed").parse().unwrap();
    assert_eq!(freed, 3 * 98_304);
    assert_eq!(e.append("c1:song", &part)["ok"], true);
}

#[test]
fn the_limits_as_built() {
    assert_eq!(MAX_LOADED, 64 << 20);
    assert_eq!(MAX_SECONDS, 600);
    assert_eq!(MAX_FILE_BYTES, 256 << 20);
    assert_eq!(MAX_MP3_BYTES, 32 << 20);
    assert_eq!(MAX_FILE_BYTES_ALL, 512 << 20);
    assert_eq!(MAX_PART_CHARS, 262_144);
    assert_eq!(crate::mixer::MAX_EFFECTS, 8);
    assert_eq!(MAX_STREAMS, 16);
    assert_eq!((MIN_RATE, MAX_RATE), (8000, 192_000));
}

#[test]
fn begin_replaces_and_stops_what_played_it() {
    let (mut e, _) = manual();
    upload(&mut e, "lnsb:song.0", "48000", &vec![9000; 22050]);
    assert_eq!(e.song("lnsb:song.0", "1")["ok"], true);
    assert_eq!(e.play("lnsb:song.0", "1")["ok"], true);
    assert_eq!(e.track("lnsb:song.0", "1")["ok"], true);
    let st = e.status();
    assert_eq!((s(&st, "voices"), s(&st, "tracks")), ("2".to_string(), "1".to_string()));
    // re-using the slot while it plays: its voices stop, the old samples are freed
    assert_eq!(e.begin("lnsb:song.0", "48000")["ok"], true);
    let st = e.status();
    assert_eq!((s(&st, "voices"), s(&st, "loadedSamples"), s(&st, "tracks")), ("0".into(), "0".into(), "0".into()));
    let buf = render(&e, 256);
    assert!(buf.iter().all(|&x| x == 0.0), "silence, not the old or half-new samples");
    assert_eq!(e.song("lnsb:song.0", "1")["why"], "sound not ended");
    e.append("lnsb:song.0", &pcm_part(&vec![-9000; 100]));
    e.end("lnsb:song.0");
    assert_eq!(e.song("lnsb:song.0", "1")["ok"], true);
    let buf = render(&e, 256);
    assert!((buf[0] - (-9000.0 / 32768.0)).abs() < 1e-6, "the new song plays: {}", buf[0]);
    // beginFile over it too
    assert_eq!(e.begin_file("lnsb:song.0")["ok"], true);
    assert_eq!(s(&e.status(), "voices"), "0");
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
    // a track needs no alive
    upload(&mut e, "lnsb:t", "22050", &vec![100; 22050]);
    e.track("lnsb:t", "1");
    t.store(60_000, Ordering::SeqCst);
    assert_eq!(s(&e.status(), "tracks"), "1");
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
    upload(&mut e, "a:x", "48000", &[0, 16384, -16384]);
    e.volume("a", "0.5");
    e.play("a:x", "1");
    let buf = render(&e, 6);
    let want = [0.0, 0.25, -0.25, 0.0, 0.0, 0.0];
    assert!(left(&buf).iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{buf:?}");
    assert_eq!(s(&e.status(), "frames"), "6");
}

#[test]
fn version_and_status_shape() {
    let (mut e, _) = manual();
    assert_eq!(
        e.version(),
        json!({"version": "0.2.0", "backend": "null", "rate": "48000",
               "formats": ["s16", "s24", "f32", "wav", "flac", "mp3", "vorbis"]})
    );
    let st = e.status();
    for k in ["backend", "voices", "loadedSamples", "frames", "tracks", "loadedBytes"] {
        assert!(st[k].is_string(), "{k}");
    }
    assert!(st["clients"].is_array());
    assert_eq!(at_rate(44100).version()["rate"], "44100");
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

// ---------------------------------------------------------------- PCM formats

#[test]
fn begin_is_begin2_mono_s16() {
    let (mut a, _) = manual();
    let (mut b, _) = manual();
    let samples: Vec<i16> = (0..3000).map(|i| (i * 13 % 2000 - 1000) as i16).collect();
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    a.begin("c:x", "22050");
    a.append("c:x", &b64::encode(&bytes));
    let r = upload2(&mut b, "c:x", "22050", "1", "s16", &bytes);
    assert_eq!(a.end("c:x"), r);
    a.play("c:x", "1");
    b.play("c:x", "1");
    assert_eq!(render(&a, 7000), render(&b, 7000));
}

#[test]
fn pcm_formats_come_out_as_they_went_in() {
    // at the device rate nothing is resampled, so every sample can be checked
    let (mut e, _) = manual();
    // s16 stereo
    let st: Vec<i16> = vec![16384, -8192, 32767, -32768, 0, 1];
    let bytes: Vec<u8> = st.iter().flat_map(|s| s.to_le_bytes()).collect();
    assert_eq!(upload2(&mut e, "c:s16", "48000", "2", "s16", &bytes), json!({"ok": true, "samples": "6"}));
    e.play("c:s16", "1");
    let out = render(&e, 4);
    let want: Vec<f32> = st.iter().map(|&v| v as f32 / 32768.0).chain([0.0, 0.0]).collect();
    assert_eq!(out, want);
    // s24 mono, packed
    let vals: [i32; 4] = [4_194_304, -8_388_608, 8_388_607, -1];
    let bytes: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
    assert_eq!(upload2(&mut e, "c:s24", "48000", "1", "s24", &bytes), json!({"ok": true, "samples": "4"}));
    e.play("c:s24", "1");
    let out = left(&render(&e, 4));
    let want: Vec<f32> = vals.iter().map(|&v| v as f32 / 8_388_608.0).collect();
    assert_eq!(out, want);
    // f32 stereo: out of range clipped, NaN silent
    let vals = [0.25f32, -0.75, 1.5, f32::NAN, -3.0, f32::INFINITY];
    let bytes: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
    assert_eq!(upload2(&mut e, "c:f32", "48000", "2", "f32", &bytes), json!({"ok": true, "samples": "6"}));
    e.play("c:f32", "1");
    assert_eq!(render(&e, 3), vec![0.25, -0.75, 1.0, 0.0, -1.0, 0.0]);
}

#[test]
fn pcm_parts_split_anywhere() {
    for (fmt, ch, bps) in [("s16", 2usize, 2usize), ("s24", 1, 3), ("s24", 2, 3), ("f32", 1, 4), ("f32", 2, 4)] {
        let (mut e, _) = manual();
        let frames = 1001;
        let vals: Vec<f32> = (0..frames * ch).map(|i| ((i * 37 % 200) as f32 - 100.0) / 128.0).collect();
        let bytes: Vec<u8> = vals
            .iter()
            .flat_map(|&v| match fmt {
                "s16" => ((v * 32768.0) as i16).to_le_bytes().to_vec(),
                "s24" => ((v * 8_388_608.0) as i32).to_le_bytes()[..3].to_vec(),
                _ => v.to_le_bytes().to_vec(),
            })
            .collect();
        assert_eq!(bytes.len(), frames * ch * bps);
        e.begin2("c:x", "48000", &ch.to_string(), fmt);
        // parts of 1, 2, 5, 7 ... bytes: samples split across parts
        let mut at = 0;
        let mut k = 1;
        while at < bytes.len() {
            let n = k.min(bytes.len() - at);
            assert_eq!(e.append("c:x", &b64::encode(&bytes[at..at + n]))["ok"], true);
            at += n;
            k = k * 3 % 11 + 1;
        }
        assert_eq!(s(&e.end("c:x"), "samples"), (frames * ch).to_string(), "{fmt} x{ch}");
        e.play("c:x", "1");
        let out = render(&e, frames);
        for f in 0..frames {
            let (l, r) = if ch == 1 { (vals[f], vals[f]) } else { (vals[2 * f], vals[2 * f + 1]) };
            assert!((out[2 * f] - l).abs() < 1e-4 && (out[2 * f + 1] - r).abs() < 1e-4, "{fmt} x{ch} frame {f}");
        }
    }
}

#[test]
fn pcm_end_refusals() {
    let (mut e, _) = manual();
    e.begin2("c:a", "8000", "1", "s24");
    e.append("c:a", &b64::encode(&[1, 2, 3, 4]));
    assert_eq!(e.end("c:a")["why"], "incomplete sample (s24 has 3 bytes a sample)");
    e.begin2("c:b", "8000", "1", "f32");
    e.append("c:b", &b64::encode(&[1, 2]));
    assert_eq!(e.end("c:b")["why"], "incomplete sample (f32 has 4 bytes a sample)");
    e.begin2("c:c", "8000", "2", "s16");
    e.append("c:c", &b64::encode(&[1, 2, 3, 4, 5, 6]));
    assert_eq!(e.end("c:c")["why"], "incomplete frame (2 channels: an even number of samples)");
    e.append("c:c", &b64::encode(&[7, 8]));
    assert_eq!(e.end("c:c"), json!({"ok": true, "samples": "4"}));
    // an empty sound ends and plays silently
    e.begin2("c:e", "8000", "2", "f32");
    assert_eq!(e.end("c:e"), json!({"ok": true, "samples": "0"}));
    assert_eq!(e.play("c:e", "1")["ok"], true);
    assert_eq!(e.track("c:e", "0")["ok"], true);
    assert!(render(&e, 10).iter().all(|&x| x == 0.0));
}

#[test]
fn device_rate_decides_resampling() {
    // a 44.1 kHz device: a 44.1 kHz sound is copied, a 48 kHz one is resampled to the same length
    let mut e = at_rate(44100);
    let samples: Vec<i16> = (0..4410).map(|i| ((i * 977) % 30000 - 15000) as i16).collect();
    upload(&mut e, "c:native", "44100", &samples);
    e.play("c:native", "1");
    let out = left(&render(&e, 4410));
    assert!(out.iter().zip(&samples).all(|(&o, &v)| o == v as f32 / 32768.0), "bit-exact at the device rate");
    upload(&mut e, "c:other", "48000", &vec![8192; 4800]);
    e.play("c:other", "1");
    let out = left(&render(&e, 4500));
    let sounding = out.iter().filter(|&&x| x != 0.0).count();
    assert!((4410..=4411).contains(&sounding), "{sounding}");
}

// ---------------------------------------------------------------- the resampler, measured

/// A tone through play() at `src` Hz on a `dst` Hz device; returns the device output (left side).
fn through(src: u32, dst: u32, tones: &[(f64, f64)], seconds: f64) -> Vec<f32> {
    let mut e = at_rate(dst);
    let n = (src as f64 * seconds) as usize;
    let x: Vec<f32> = (0..n)
        .map(|i| {
            tones.iter().map(|&(f, a)| a * (2.0 * std::f64::consts::PI * f * i as f64 / src as f64).sin()).sum::<f64>() as f32
        })
        .collect();
    let bytes: Vec<u8> = x.iter().flat_map(|v| v.to_le_bytes()).collect();
    upload2(&mut e, "m:tone", &src.to_string(), "1", "f32", &bytes);
    e.play("m:tone", "1");
    left(&render(&e, (dst as f64 * seconds) as usize))
}

/// The same tone through plain linear interpolation (0.1's resampler), for comparison.
fn linear(src: u32, dst: u32, f: f64, a: f64, seconds: f64) -> Vec<f32> {
    let n = (src as f64 * seconds) as usize;
    let x: Vec<f64> = (0..n).map(|i| a * (2.0 * std::f64::consts::PI * f * i as f64 / src as f64).sin()).collect();
    let step = src as f64 / dst as f64;
    (0..(dst as f64 * seconds) as usize)
        .map(|j| {
            let p = j as f64 * step;
            let i = p as usize;
            let t = p - i as f64;
            let b = if i + 1 < n { x[i + 1] } else { x[i] };
            (x[i.min(n - 1)] * (1.0 - t) + b * t) as f32
        })
        .collect()
}

#[test]
fn resampler_images_1khz_22050_to_48000() {
    let out = through(22050, 48000, &[(1000.0, 0.5)], 2.0);
    // one second, away from the start: exact bins of 1 Hz
    let win = &out[24000..72000];
    let (amp, rest) = tone_and_rest(win, 48000.0, 1000.0);
    assert!((amp - 0.5).abs() < 0.001, "the tone keeps its level: {amp}");
    // the images of a 22050 Hz source: 22050 +- 1000, and 44100 +- 1000 folded at 24 kHz
    let images: Vec<(f64, f64)> =
        [21050.0, 23050.0, 4900.0, 2900.0].iter().map(|&f| (f, level_db(win, 48000.0, f, amp))).collect();
    let worst = images.iter().map(|x| x.1).fold(f64::MIN, f64::max);
    let lin = linear(22050, 48000, 1000.0, 0.5, 2.0);
    let (_, lin_rest) = tone_and_rest(&lin[24000..72000], 48000.0, 1000.0);
    let lin_image = level_db(&lin[24000..72000], 48000.0, 21050.0, 0.5);
    eprintln!(
        "RESAMPLER 1 kHz 22050->48000: everything but the tone {rest:.1} dB, images {images:?} (worst {worst:.1} dB); \
         linear interpolation: {lin_rest:.1} dB, image at 21050 Hz {lin_image:.1} dB"
    );
    assert!(worst < -110.0, "images {images:?}");
    assert!(rest < -100.0, "rest {rest}");
    assert!(rest < lin_rest - 40.0, "well below plain linear interpolation ({lin_rest})");
}

#[test]
fn resampler_10khz_and_downsampling() {
    // near the top of a 22050 Hz source's band
    let out = through(22050, 48000, &[(9000.0, 0.5)], 2.0);
    let win = &out[24000..72000];
    let (amp, rest) = tone_and_rest(win, 48000.0, 9000.0);
    eprintln!("RESAMPLER 9 kHz 22050->48000: level {amp:.4}, everything else {rest:.1} dB");
    assert!(amp > 0.49 && rest < -90.0, "{amp} {rest}");
    // 10 kHz from 44.1 kHz
    let out = through(44100, 48000, &[(10000.0, 0.5)], 2.0);
    let win = &out[24000..72000];
    let (amp, rest) = tone_and_rest(win, 48000.0, 10000.0);
    eprintln!("RESAMPLER 10 kHz 44100->48000: level {amp:.4}, everything else {rest:.1} dB");
    assert!(amp > 0.499 && rest < -100.0, "{amp} {rest}");
    // 96 kHz to 48 kHz: a 30 kHz tone must not fold down to 18 kHz
    let out = through(96000, 48000, &[(1000.0, 0.5), (30000.0, 0.5)], 2.0);
    let win = &out[24000..72000];
    let (amp, rest) = tone_and_rest(win, 48000.0, 1000.0);
    let alias = level_db(win, 48000.0, 18000.0, amp);
    eprintln!("RESAMPLER 96000->48000: 1 kHz level {amp:.4}, alias of 30 kHz at 18 kHz {alias:.1} dB, all else {rest:.1} dB");
    assert!(amp > 0.499 && alias < -100.0 && rest < -95.0, "{amp} {alias} {rest}");
    // 48 kHz on a 44.1 kHz device
    let out = through(48000, 44100, &[(1000.0, 0.5)], 2.0);
    let win = &out[22050..66150];
    let (amp, rest) = tone_and_rest(win, 44100.0, 1000.0);
    eprintln!("RESAMPLER 1 kHz 48000->44100: level {amp:.4}, everything else {rest:.1} dB");
    assert!(amp > 0.499 && rest < -100.0, "{amp} {rest}");
}

#[test]
fn looping_resampled_song_has_no_click() {
    // 220 periods of 440 Hz in 0.5 s at 22050 Hz: a seamless loop; resampled, it must stay a clean tone
    let mut e = at_rate(48000);
    let x = sine(22050, 440.0, 0.5, 0.5);
    let bytes: Vec<u8> = x.iter().flat_map(|v| v.to_le_bytes()).collect();
    upload2(&mut e, "m:loop", "22050", "1", "f32", &bytes);
    e.song("m:loop", "1");
    let out = left(&render(&e, 48000 * 2));
    // across the wraps at 0.5, 1.0 and 1.5 s
    let (amp, rest) = tone_and_rest(&out[12000..84000], 48000.0, 440.0);
    eprintln!("LOOP 440 Hz across 3 wraps: level {amp:.4}, everything else {rest:.1} dB");
    assert!(amp > 0.499 && rest < -100.0, "{amp} {rest}");
}

// ---------------------------------------------------------------- files

#[test]
fn wav_files_in_every_shape() {
    for (rate, ch, bits) in [(22050u32, 1u16, 16u16), (44100, 2, 24), (48000, 2, 32), (8000, 1, 24)] {
        let (mut e, _) = manual();
        let frames = (rate / 2) as usize;
        let vals: Vec<f32> = (0..frames * ch as usize).map(|i| ((i * 31 % 400) as f32 - 200.0) / 256.0).collect();
        let file = wav(rate, ch, bits, &vals);
        let r = upload_file(&mut e, "c:w", &file, 7777);
        assert_eq!(
            r,
            json!({"ok": true, "format": "wav", "rate": rate.to_string(), "channels": ch.to_string(),
                   "seconds": "0.500", "stream": "0"}),
            "{rate} {ch} {bits}"
        );
        assert_eq!(e.end("c:w"), r, "end again gives the same answer");
        assert_eq!(s(&e.status(), "loadedSamples"), (frames * ch as usize).to_string());
        assert_eq!(s(&e.status(), "loadedBytes"), "0", "decoded: the file's bytes are let go");
        if rate == 48000 {
            e.play("c:w", "1");
            let out = render(&e, frames);
            for f in 0..frames {
                assert_eq!(out[2 * f], vals[2 * f]);
                assert_eq!(out[2 * f + 1], vals[2 * f + 1]);
            }
        }
    }
}

#[test]
fn fixture_files_decode() {
    for (name, file, format, rate, ch, secs_lo, secs_hi) in [
        ("flac", FLAC48, "flac", "48000", "2", 0.299, 0.301),
        ("mp3 stereo", MP3_44, "mp3", "44100", "2", 0.49, 0.53),
        ("mp3 mono 22k", MP3_22, "mp3", "22050", "1", 0.39, 0.43),
        ("vorbis", OGG44, "vorbis", "44100", "2", 0.49, 0.51),
    ] {
        let (mut e, _) = manual();
        let r = upload_file(&mut e, "c:f", file, 1000);
        assert_eq!((s(&r, "format"), s(&r, "rate"), s(&r, "channels")), (format.into(), rate.into(), ch.into()), "{name}: {r}");
        let secs: f64 = s(&r, "seconds").parse().unwrap();
        assert!((secs_lo..=secs_hi).contains(&secs), "{name}: {secs}");
        assert_eq!(s(&r, "stream"), "0");
        // the tones: 440 Hz left, 660 Hz right (mono: 440 on both)
        e.play("c:f", "1");
        // from 60 ms on: past an MP3 encoder's start-up (its first frames ramp in)
        let out = render(&e, 12000);
        let (l, rr) = (left(&out[2 * 2880..]), right(&out[2 * 2880..]));
        let (fl, fr) = (frequency(&l, 48000), frequency(&rr, 48000));
        let want_r = if ch == "2" { 660.0 } else { 440.0 };
        eprintln!("FILE {name}: crossings say {fl:.1} / {fr:.1} Hz");
        // the exact frequencies: a fit at 440 / 660 Hz finds the whole tone only if the rate is right
        let (al, restl) = tone_and_rest(&l, 48000.0, 440.0);
        let (ar, restr) = tone_and_rest(&rr, 48000.0, want_r);
        eprintln!("FILE {name}: left {al:.3} (rest {restl:.1} dB), right {ar:.3} (rest {restr:.1} dB)");
        assert!((al - 0.5).abs() < 0.03 && (ar - 0.5).abs() < 0.03, "{name}: {al} {ar}");
        assert!(restl < -20.0 && restr < -20.0, "{name}: {restl} {restr}");
        assert!((fl - 440.0).abs() < 3.0 && (fr - want_r).abs() < 3.0, "{name}: {fl} {fr}");
    }
}

#[test]
fn refused_files() {
    for (file, why) in [
        (OPUS, "Opus is not supported (WAV, FLAC, MP3 or Ogg Vorbis)"),
        (AAC, "AAC is not supported (WAV, FLAC, MP3 or Ogg Vorbis)"),
        (M4A, "MP4/M4A (AAC or ALAC) is not supported (WAV, FLAC, MP3 or Ogg Vorbis)"),
        (b"just some text, not a sound file", "unknown file format (WAV, FLAC, MP3 or Ogg Vorbis)"),
    ] {
        let (mut e, _) = manual();
        assert_eq!(upload_file(&mut e, "c:f", file, 500), json!({"ok": false, "why": why}));
        assert_eq!(e.play("c:f", "1")["why"], "sound not ended");
        assert_eq!(s(&e.status(), "loadedBytes"), file.len().to_string(), "the bytes stay until replaced");
    }
    let (mut e, _) = manual();
    e.begin_file("c:empty");
    assert_eq!(e.end("c:empty")["why"], "empty file");
    // a file whose start is right but the rest is not
    let mut bad = FLAC48[..42].to_vec();
    bad.extend([0u8; 100]);
    let r = upload_file(&mut e, "c:bad", &bad, 1000);
    assert_eq!(r["ok"], false, "{r}");
    // more bytes after a refusal, then end() again
    e.begin_file("c:late");
    e.append("c:late", &b64::encode(&FLAC48[..100]));
    assert_eq!(e.end("c:late")["ok"], false);
    e.append("c:late", &b64::encode(&FLAC48[100..]));
    assert_eq!(s(&e.end("c:late"), "format"), "flac");
}

/// An engine that streams every file (no file is decoded into memory).
fn streaming() -> Engine {
    let mut e = at_rate(48000);
    e.set_limits(Limits { memory_seconds: 0.0, ..Limits::default() });
    e
}

#[test]
fn long_files_stream() {
    // 31 s: over the 30 s line, so it stays compressed and decodes while it plays
    let mut e = at_rate(48000);
    let x = sine(8000, 250.0, 31.0, 0.5);
    let file = wav(8000, 1, 16, &x);
    let r = upload_file(&mut e, "mp:long", &file, 196_608);
    assert_eq!(
        r,
        json!({"ok": true, "format": "wav", "rate": "8000", "channels": "1", "seconds": "31.000", "stream": "1"})
    );
    let st = e.status();
    assert_eq!((s(&st, "loadedSamples"), s(&st, "loadedBytes")), ("0".into(), file.len().to_string()));
    assert_eq!(e.play("mp:long", "1")["why"], "a long file plays with song() or track(), not play()");
    assert_eq!(e.track("mp:long", "0")["ok"], true);
    let out = left(&render(&e, 48000));
    assert!((frequency(&out[1000..], 48000) - 250.0).abs() < 1.0);
    let p = e.position("mp");
    assert_eq!((s(&p, "seconds"), s(&p, "duration"), s(&p, "playing")), ("1.000".into(), "31.000".into(), "1".into()));
    // and as a song
    upload_file(&mut e, "mp:long2", &file, 196_608);
    assert_eq!(e.song("mp:long2", "1")["ok"], true);
    assert_eq!(s(&e.status(), "voices"), "1");
    assert_eq!(e.unload("mp"), json!({"ok": true, "freed": "0", "freedBytes": (2 * file.len()).to_string()}));
    assert_eq!(s(&e.status(), "loadedBytes"), "0");
}

#[test]
fn streamed_files_play_like_decoded_ones() {
    // the same file, decoded into memory and streamed, through the same resampler: the same output
    for (name, file, tol) in [("flac", FLAC48, 1e-6f32), ("mp3", MP3_44, 1e-5), ("vorbis", OGG44, 1e-5), ("mp3 22k", MP3_22, 1e-5)] {
        let mut mem = at_rate(48000);
        let mut st = streaming();
        assert_eq!(s(&upload_file(&mut mem, "c:f", file, 3000), "stream"), "0");
        assert_eq!(s(&upload_file(&mut st, "c:f", file, 3000), "stream"), "1", "{name}");
        mem.track("c:f", "0");
        st.track("c:f", "0");
        // in odd buffer sizes, like a device
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for n in [1usize, 7, 480, 512, 1024, 333, 4096, 4096, 4096, 4096, 4096] {
            a.extend(render(&mem, n));
            b.extend(render(&st, n));
        }
        let worst = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(worst <= tol, "{name}: {worst}");
        assert!(rms(&a) > 0.2, "{name}: it plays");
        let (pm, ps) = (mem.position("c"), st.position("c"));
        assert_eq!(pm, ps, "{name}");
    }
}

#[test]
fn seek_and_position_on_a_stream() {
    for (name, file) in [("flac", FLAC48), ("mp3", MP3_44), ("vorbis", OGG44)] {
        let mut e = streaming();
        let mut mem = at_rate(48000);
        let r = upload_file(&mut e, "mp:f", file, 4096);
        upload_file(&mut mem, "mp:f", file, 4096);
        let dur = s(&r, "seconds");
        e.track("mp:f", "0");
        mem.track("mp:f", "0");
        render(&e, 2400);
        let p = e.position("mp");
        assert_eq!((s(&p, "playing"), s(&p, "duration")), ("1".to_string(), dur.clone()), "{name}");
        let at: f64 = s(&p, "seconds").parse().unwrap();
        assert!((at - 0.05).abs() < 0.0011, "{name}: {at}");
        // seek, then the same samples as the decoded copy seeked to the same place
        assert_eq!(e.seek("mp", "0.2"), json!({"ok": true, "seconds": "0.200"}), "{name}");
        mem.seek("mp", "0.2");
        assert_eq!(s(&e.position("mp"), "seconds"), "0.200");
        let (a, b) = (render(&e, 2400), render(&mem, 2400));
        // past the first few frames (the stream has no history before the seek point)
        let worst = a[200..].iter().zip(&b[200..]).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(worst < 2e-3, "{name}: after a seek {worst}");
        assert_eq!(s(&e.position("mp"), "seconds"), "0.250");
        // pause holds the place
        e.pause("mp");
        assert!(render(&e, 1000).iter().all(|&x| x == 0.0));
        let p = e.position("mp");
        assert_eq!((s(&p, "seconds"), s(&p, "playing")), ("0.250".into(), "0".into()));
        e.resume("mp");
        render(&e, 480);
        assert_eq!(s(&e.position("mp"), "seconds"), "0.260");
        // past the end: it ends, stays, and answers its duration
        assert_eq!(s(&e.seek("mp", "99"), "seconds"), dur);
        render(&e, 4800);
        let p = e.position("mp");
        assert_eq!((s(&p, "seconds"), s(&p, "playing")), (dur.clone(), "0".into()), "{name}");
        e.tick();
        assert_eq!(s(&e.position("mp"), "playing"), "0", "an ended track stays");
        assert_eq!(s(&e.status(), "tracks"), "0");
        // resume plays it again from the start
        e.resume("mp");
        let out = render(&e, 4800);
        assert!(rms(&out) > 0.1, "{name}: plays again");
        assert_eq!(s(&e.position("mp"), "seconds"), "0.100");
        e.stop_track("mp");
        assert_eq!(e.position("mp")["why"], "no track");
    }
}

#[test]
fn looping_stream_wraps_position() {
    for (name, file) in [("flac", FLAC48), ("mp3", MP3_44), ("vorbis", OGG44)] {
        let mut e = streaming();
        let r = upload_file(&mut e, "mp:f", file, 4096);
        let dur: f64 = s(&r, "seconds").parse().unwrap();
        e.track("mp:f", "1");
        let mut seen_wrap = false;
        let mut last = 0.0;
        for _ in 0..40 {
            render(&e, 960);
            let p: f64 = s(&e.position("mp"), "seconds").parse().unwrap();
            assert!(p <= dur + 0.0005, "{name}: {p} > {dur}");
            if p < last {
                seen_wrap = true;
            }
            last = p;
        }
        assert!(seen_wrap, "{name}: 0.8 s of a {dur} s loop wraps");
        assert_eq!(s(&e.position("mp"), "playing"), "1");
        let out = render(&e, 9600);
        assert!(rms(&out) > 0.2, "{name}: still sounding after wrapping");
    }
}

#[test]
fn seek_and_position_on_memory_tracks() {
    let (mut e, _) = manual();
    let x: Vec<i16> = (0..48000).map(|i| (i % 1000 + 100) as i16).collect();
    upload(&mut e, "mp:t", "48000", &x);
    assert_eq!(e.track("mp:t", "0")["ok"], true);
    render(&e, 4800);
    assert_eq!(
        e.position("mp"),
        json!({"ok": true, "id": "mp:t", "seconds": "0.100", "duration": "1.000", "playing": "1"})
    );
    assert_eq!(e.seek("mp", "0.5"), json!({"ok": true, "seconds": "0.500"}));
    let out = left(&render(&e, 10));
    assert_eq!(out[0], x[24000] as f32 / 32768.0, "exactly there");
    e.pause("mp");
    e.seek("mp", "0.25");
    let p = e.position("mp");
    assert_eq!((s(&p, "seconds"), s(&p, "playing")), ("0.250".into(), "0".into()), "a seek keeps a pause");
    e.resume("mp");
    // the volume applies to the track
    e.volume("mp", "0.5");
    let out = left(&render(&e, 1));
    assert_eq!(out[0], x[12000] as f32 / 32768.0 * 0.5);
    // looping: the position stays inside the sound
    e.track("mp:t", "1");
    render(&e, 48000 + 4800);
    assert_eq!(s(&e.position("mp"), "seconds"), "0.100");
    // stopAll stops the track too; a song and effects of another client play on
    upload(&mut e, "lb:s", "48000", &x);
    e.song("lb:s", "1");
    e.stop_all("mp");
    assert_eq!(e.position("mp")["why"], "no track");
    assert_eq!(s(&e.status(), "voices"), "1");
}

#[test]
fn file_and_stream_limits() {
    let mut e = streaming();
    e.set_limits(Limits { file_bytes: 30_000, file_bytes_all: 50_000, memory_seconds: 0.0, ..Limits::default() });
    // one file
    e.begin_file("a:big");
    e.append("a:big", &b64::encode(&[0u8; 20_000]));
    assert_eq!(e.append("a:big", &b64::encode(&[0u8; 10_001])), json!({"ok": false, "why": "file too big (at most 30000 bytes)"}));
    assert_eq!(e.append("a:big", &b64::encode(&[0u8; 10_000]))["bytes"], "30000");
    // in all
    e.begin_file("b:big");
    assert_eq!(e.append("b:big", &b64::encode(&[0u8; 20_001])), json!({"ok": false, "why": "too many file bytes loaded (50000 in all)"}));
    e.begin_file("a:big");
    assert_eq!(s(&e.status(), "loadedBytes"), "0", "begin again frees it");
    assert_eq!(s(&upload_file(&mut e, "a:f", FLAC48, 30_000), "stream"), "1");
    assert_eq!(s(&upload_file(&mut e, "b:f", FLAC48, 30_000), "stream"), "1");
    e.begin_file("c:f");
    assert_eq!(e.append("c:f", &b64::encode(FLAC48))["why"], "too many file bytes loaded (50000 in all)");
    assert_eq!(e.unload("a"), json!({"ok": true, "freed": "0", "freedBytes": FLAC48.len().to_string()}));
    assert_eq!(e.append("c:f", &b64::encode(FLAC48))["ok"], true);
    // files playing at once
    let mut e = streaming();
    e.set_limits(Limits { streams: 2, memory_seconds: 0.0, ..Limits::default() });
    for c in ["a", "b", "c"] {
        upload_file(&mut e, &format!("{c}:f"), FLAC48, 30_000);
    }
    assert_eq!(e.track("a:f", "1")["ok"], true);
    assert_eq!(e.song("b:f", "1")["ok"], true);
    assert_eq!(e.track("c:f", "1"), json!({"ok": false, "why": "too many files playing (2 songs and tracks in all)"}));
    assert_eq!(e.track("a:f", "0")["ok"], true, "replacing a client's own stream is fine");
    e.stop_track("a");
    assert_eq!(e.track("c:f", "1")["ok"], true);
}

/// Appends `file` to a begun file upload in full-size parts; the last reply.
fn append_all(e: &mut Engine, id: &str, file: &[u8]) -> Value {
    let mut r = json!(null);
    for p in file.chunks(196_608) {
        r = e.append(id, &b64::encode(p));
        assert_eq!(r["ok"], true, "{r}");
    }
    r
}

#[test]
fn mp3_files_over_32_mb_are_refused() {
    // as built: an MP3 of exactly 32 MB is taken and ends; one more byte is refused and not added
    let mut e = streaming();
    let mut file = MP3_44.to_vec();
    file.resize(MAX_MP3_BYTES, 0);
    e.begin_file("a:big");
    assert_eq!(append_all(&mut e, "a:big", &file)["bytes"], MAX_MP3_BYTES.to_string());
    assert_eq!(e.append("a:big", &b64::encode(&[0])), json!({"ok": false, "why": "MP3 files over 32 MB are refused"}));
    assert_eq!(e.append("a:big", "")["bytes"], MAX_MP3_BYTES.to_string(), "the refused byte was not added");
    assert_eq!(s(&e.status(), "loadedBytes"), MAX_MP3_BYTES.to_string());
    assert_eq!(s(&e.end("a:big"), "format"), "mp3");
    // other formats keep the 256 MB limit
    let mut flac = FLAC48.to_vec();
    flac.resize(MAX_MP3_BYTES + 1, 0);
    e.begin_file("b:flac");
    assert_eq!(append_all(&mut e, "b:flac", &flac)["bytes"], (MAX_MP3_BYTES + 1).to_string());

    // with the limit shrunk to 1 MB: tagged and bare MP3s, in parts or with a short first part
    let mut e = streaming();
    e.set_limits(Limits { mp3_bytes: 1 << 20, memory_seconds: 0.0, ..Limits::default() });
    let over = json!({"ok": false, "why": "MP3 files over 1 MB are refused"});
    let bare = &MP3_22[45..];
    assert_eq!(sniff(bare), Ok(Format::Mp3), "MP3_22 without its ID3 tag");
    for (id, mp3) in [("a:tagged", MP3_22), ("a:bare", bare)] {
        let mut file = mp3.to_vec();
        file.resize(1 << 20, 0);
        e.begin_file(id);
        append_all(&mut e, id, &file);
        assert_eq!(e.append(id, &b64::encode(&[0; 7])), over, "{id}");
        assert_eq!(e.append(id, "")["bytes"], (1 << 20).to_string(), "{id}");
        // the part that crosses the limit is the first one, or follows a head too short to sniff
        e.begin_file(id);
        assert_eq!(e.append(id, &b64::encode(&file[..196_607])), json!({"ok": true, "bytes": "196607"}));
        e.begin_file(id);
        assert_eq!(e.append(id, &b64::encode(&file[..3]))["ok"], true);
        assert_eq!(e.append(id, &b64::encode(&file[3..196_608]))["ok"], true);
        // (a limit under one part, below 1 MB: the reply's figure is 0 then)
        let mut small = Limits { mp3_bytes: 100_000, memory_seconds: 0.0, ..Limits::default() };
        e.set_limits(small);
        e.begin_file(id);
        let r = e.append(id, &b64::encode(&file[..150_000]));
        assert!(r["ok"] == false && s(&r, "why").starts_with("MP3 files over"), "{id} {r}");
        e.begin_file(id);
        assert_eq!(e.append(id, &b64::encode(&file[..3]))["ok"], true, "a 3-byte head is not sniffed yet");
        let r = e.append(id, &b64::encode(&file[3..150_000]));
        assert!(r["ok"] == false && s(&r, "why").starts_with("MP3 files over"), "{id} {r}");
        assert_eq!(e.append(id, "")["bytes"], "3");
        small.mp3_bytes = 1 << 20;
        e.set_limits(small);
    }
    assert_eq!(s(&e.status(), "loadedBytes"), "6", "each id holds only its 3-byte head");
    // WAV, FLAC, Ogg Vorbis and unknown bytes go past it
    let pcm: Vec<f32> = (0..600_000).map(|i| ((i % 100) as f32 - 50.0) / 100.0).collect();
    for (id, mut file) in [
        ("b:wav", wav(48000, 1, 16, &pcm)),
        ("b:flac", FLAC48.to_vec()),
        ("b:ogg", OGG44.to_vec()),
        ("b:junk", vec![0x55; 10]),
    ] {
        file.resize(file.len().max(2 << 20), 0);
        e.begin_file(id);
        assert_eq!(append_all(&mut e, id, &file)["bytes"], file.len().to_string(), "{id}");
    }
}

/// A deterministic xorshift.
fn rng(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn damaged_files_never_crash() {
    // truncated and bit-flipped copies of every format: end() answers, and anything that ends plays,
    // seeks and loops without crashing
    let wav16 = wav(22050, 2, 16, &sine(22050, 440.0, 0.3, 0.5).iter().flat_map(|&v| [v, -v]).collect::<Vec<_>>());
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut ended = 0;
    let mut tried = 0;
    for (name, file) in [("wav", &wav16[..]), ("flac", FLAC48), ("mp3", MP3_44), ("mp3 22k", MP3_22), ("vorbis", OGG44)] {
        let mut copies: Vec<Vec<u8>> = Vec::new();
        for cut in (1..file.len()).step_by((file.len() / 40).max(1)) {
            copies.push(file[..cut].to_vec());
        }
        for _ in 0..150 {
            let mut c = file.to_vec();
            let flips = 1 + rng(&mut seed) % 8;
            for _ in 0..flips {
                let at = (rng(&mut seed) % c.len() as u64) as usize;
                c[at] ^= 1 << (rng(&mut seed) % 8);
            }
            copies.push(c);
        }
        for (i, c) in copies.iter().enumerate() {
            for stream in [false, true] {
                tried += 1;
                let mut e = if stream { streaming() } else { at_rate(48000) };
                let r = upload_file(&mut e, "z:f", c, 2048);
                assert!(r["ok"].is_boolean(), "{name} copy {i}: {r}");
                if r["ok"] == true {
                    ended += 1;
                    e.track("z:f", "1");
                    e.song("z:f", "0");
                    render(&e, 4096);
                    render(&e, 4096);
                    e.seek("z", "0.1");
                    render(&e, 2048);
                    e.seek("z", "99");
                    render(&e, 2048);
                    assert!(e.position("z")["ok"].is_boolean());
                }
            }
        }
    }
    eprintln!("DAMAGED FILES: {tried} tried, {ended} ended and played");
}

/// A 16-bit PCM file whose header claims `claimed` frames: RF64 (its ds64 count) or Sony Wave64 (a
/// fact chunk, which dr_wav takes as it is).
fn claims(w64: bool, rate: u32, channels: u16, samples: &[f32], claimed: u64) -> Vec<u8> {
    let riff = wav(rate, channels, 16, samples);
    let (fmt, data) = (&riff[20..36], &riff[44..]);
    let mut v = Vec::new();
    if w64 {
        let guid = |four: &[u8; 4]| {
            let mut g = four.to_vec();
            g.extend([0xF3, 0xAC, 0xD3, 0x11, 0x8C, 0xD1, 0x00, 0xC0, 0x4F, 0x8E, 0xDB, 0x8A]);
            g
        };
        let total = 40 + (24 + 16) + (24 + 8) + 24 + data.len() as u64;
        v.extend([0x72, 0x69, 0x66, 0x66, 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00]);
        v.extend(total.to_le_bytes());
        v.extend(guid(b"wave"));
        v.extend(guid(b"fmt "));
        v.extend(40u64.to_le_bytes());
        v.extend(fmt);
        v.extend(guid(b"fact"));
        v.extend(32u64.to_le_bytes());
        v.extend(claimed.to_le_bytes());
        v.extend(guid(b"data"));
        v.extend((24 + data.len() as u64).to_le_bytes());
    } else {
        v.extend(b"RF64");
        v.extend(u32::MAX.to_le_bytes());
        v.extend(b"WAVE");
        v.extend(b"ds64");
        v.extend(28u32.to_le_bytes());
        v.extend((72 + data.len() as u64).to_le_bytes()); // RIFF size
        v.extend((data.len() as u64).to_le_bytes()); // data size
        v.extend(claimed.to_le_bytes()); // sample count
        v.extend(0u32.to_le_bytes()); // table length
        v.extend(b"fmt ");
        v.extend(16u32.to_le_bytes());
        v.extend(fmt);
        v.extend(b"data");
        v.extend(u32::MAX.to_le_bytes());
    }
    v.extend(data);
    v
}

#[test]
fn absurd_lengths_do_not_overflow() {
    // a header can claim any 64-bit length: end() answers, and the file plays, seeks and loops
    // without an overflow (the test profile checks them)
    let x: Vec<f32> = sine(8000, 440.0, 0.25, 0.5).iter().flat_map(|&v| [v, -v]).collect();
    for w64 in [false, true] {
        for claimed in [u64::MAX, u64::MAX - 1, 1 << 63, 1 << 41, 3] {
            let file = claims(w64, 8000, 2, &x, claimed);
            for stream in [false, true] {
                let mut e = if stream { streaming() } else { at_rate(48000) };
                let r = upload_file(&mut e, "z:f", &file, 1000);
                assert_eq!(r["ok"], true, "{w64} {claimed}: {r}");
                let secs: f64 = s(&r, "seconds").parse().unwrap();
                assert!(secs <= MAX_FRAMES as f64 / 8000.0, "{w64} {claimed}: {r}");
                if !w64 {
                    assert_eq!(s(&r, "seconds"), "0.250", "RF64 PCM: the ds64 count is not believed");
                } else if claimed > MAX_FRAMES {
                    assert_eq!(s(&r, "seconds"), "137438953.472", "Wave64: the claim is cut to MAX_FRAMES");
                }
                for looping in ["0", "1"] {
                    assert_eq!(e.track("z:f", looping)["ok"], true);
                    render(&e, 4800);
                    for to in ["1e300", "99999999999", "0.1", "18446744073709551615"] {
                        e.seek("z", to);
                        render(&e, 4800);
                        assert!(e.position("z")["ok"].is_boolean());
                    }
                }
            }
        }
    }
}

/// FLAC_SILENT's frames repeated up to `bytes` bytes (silence compresses about 15000 to 1 this way);
/// with `known`, the STREAMINFO gives the real length.
fn flac_bomb(bytes: usize, known: bool) -> Vec<u8> {
    let (head, frames) = FLAC_SILENT.split_at(42);
    let n = (bytes - head.len()) / frames.len();
    let mut v = head.to_vec();
    if known {
        let total = (n * 16 * 65535) as u64;
        v[8 + 13] = (v[8 + 13] & 0xF0) | (total >> 32) as u8;
        v[8 + 14..8 + 18].copy_from_slice(&(total as u32).to_be_bytes());
    }
    for _ in 0..n {
        v.extend(frames);
    }
    v
}

#[test]
fn flac_bombs_stay_quick() {
    use std::time::{Duration, Instant};
    // without a length in its header the file is measured by decoding, only so far
    let file = flac_bomb(196_608, false);
    let mut e = at_rate(48000);
    let t = Instant::now();
    let r = upload_file(&mut e, "z:f", &file, 196_608);
    eprintln!("FLAC BOMB: end() without a length {:?}", t.elapsed());
    assert_eq!(
        r,
        json!({"ok": false, "why": "the file's header gives no length, and it is too long to measure (at most 43 s for this file)"})
    );
    // (about 0.1 s on an M4, more under the sanitizers or a loaded machine; uncapped it took 10 s)
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    // with the length in its header (361 copies of 16 frames of 65535 samples at 192 kHz), or a
    // header that claims far more (2^36 - 1 frames, its most): it streams, and its seeks stay quick
    let mut lying = flac_bomb(196_608, true);
    lying[8 + 13] |= 0x0F;
    lying[8 + 14..8 + 18].copy_from_slice(&[0xFF; 4]);
    for (file, seconds) in [(flac_bomb(196_608, true), "1971.511"), (lying, "357913.941")] {
        let mut e = at_rate(48000);
        let r = upload_file(&mut e, "z:f", &file, 196_608);
        assert_eq!((s(&r, "seconds"), s(&r, "stream")), (seconds.into(), "1".into()), "{r}");
        e.track("z:f", "0");
        for to in ["985", "1971", "1e300", "0.5", "1500", "1971.4", "3", "357913", "200000"] {
            let t = Instant::now();
            assert!(e.seek("z", to)["ok"].is_boolean());
            render(&e, 4800);
            eprintln!("FLAC BOMB: seek to {to} and 4800 frames {:?}", t.elapsed());
            assert!(t.elapsed() < Duration::from_secs(1), "seek to {to}: {:?}", t.elapsed());
        }
    }
}

#[test]
fn huge_vorbis_comments_are_skipped() {
    use std::time::{Duration, Instant};
    // stb_vorbis read a comment byte by byte, up to the length it claims (here 1.3 GB, into an
    // allocation that big); with STB_VORBIS_NO_COMMENTS the comment packet is skipped
    let mut e = at_rate(48000);
    let t = Instant::now();
    let r = upload_file(&mut e, "z:f", OGG_COMMENT, 4096);
    eprintln!("VORBIS COMMENT: end() {:?}: {r}", t.elapsed());
    assert!(r["ok"].is_boolean());
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
}

#[test]
fn flac_seek_without_a_ratio() {
    // dr_flac's binary-search seek divided by zero (a frame at position 0 gives no compression
    // ratio) and turned inf into an integer: undefined behaviour, which only the UBSan build of the
    // tests sees (fuzz/run.sh asan-tests); here it must at least answer
    let mut e = streaming();
    let r = upload_file(&mut e, "z:f", FLAC_SEEK, 4096);
    assert_eq!(r["ok"], true, "{r}");
    let secs: f64 = s(&r, "seconds").parse().unwrap();
    e.track("z:f", "0");
    for i in 0..=40 {
        for to in [secs * i as f64 / 40.0, secs * 0.95, secs * i as f64 / 400.0, secs * 0.5] {
            assert!(e.seek("z", &format!("{to:.4}"))["ok"].is_boolean());
            render(&e, 960);
        }
    }
}

#[test]
fn vorbis_seeks_in_a_damaged_file() {
    // stb_vorbis asserted on file data while seeking, and the module keeps asserts on: the assert
    // aborted the whole process. Now the seek fails and playing goes on.
    let mut e = streaming();
    let r = upload_file(&mut e, "z:f", OGG_SEEK, 4096);
    assert_eq!(r["ok"], true, "{r}");
    let secs: f64 = s(&r, "seconds").parse().unwrap();
    e.track("z:f", "1");
    for i in 0..=200 {
        let to = format!("{:.4}", secs * i as f64 / 200.0);
        assert!(e.seek("z", &to)["ok"].is_boolean());
        render(&e, 480);
    }
    for to in ["0", "1e300", "0.0000001", "99999999999"] {
        assert!(e.seek("z", to)["ok"].is_boolean());
        render(&e, 480);
    }
}
