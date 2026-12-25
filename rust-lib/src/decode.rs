//! Sound files: which format a file is (from its first bytes), and a decoder over its bytes in memory
//! (csrc/ga_decode.c: miniaudio's WAV, FLAC and MP3 decoders, and stb_vorbis for Ogg Vorbis).
//!
//! The format is decided here and handed to the C side, so a file is never guessed at: Opus, AAC
//! and the rest are refused by name.

use std::ffi::{c_int, c_longlong, c_uint, c_ulonglong, c_void};
use std::sync::Arc;

extern "C" {
    fn ga_dec_open(
        data: *const c_void,
        size: usize,
        format: c_int,
        out_dec: *mut *mut c_void,
        out_channels: *mut c_uint,
        out_native_channels: *mut c_uint,
        out_rate: *mut c_uint,
    ) -> c_int;
    fn ga_dec_length(dec: *mut c_void) -> c_ulonglong;
    fn ga_dec_read(dec: *mut c_void, out: *mut f32, frames: c_ulonglong) -> c_longlong;
    fn ga_dec_seek(dec: *mut c_void, frame: c_ulonglong) -> c_int;
    fn ga_dec_close(dec: *mut c_void);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Wav,
    Flac,
    Mp3,
    Vorbis,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::Mp3 => "mp3",
            Format::Vorbis => "vorbis",
        }
    }

    fn code(self) -> c_int {
        match self {
            Format::Wav => 1,
            Format::Flac => 2,
            Format::Mp3 => 3,
            Format::Vorbis => 4,
        }
    }
}

const KINDS: &str = "(WAV, FLAC, MP3 or Ogg Vorbis)";

/// An MPEG audio frame header at the start of `b`: Ok(true) for MPEG layer I/II/III, Ok(false) for
/// an ADTS (AAC) header, Err for neither.
fn mpeg_sync(b: &[u8]) -> Result<bool, ()> {
    if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
        return Err(());
    }
    let layer = (b[1] >> 1) & 3;
    if layer == 0 {
        // ADTS: 12 sync bits, then layer 00
        return if b[1] & 0xF0 == 0xF0 { Ok(false) } else { Err(()) };
    }
    let version = (b[1] >> 3) & 3;
    let bitrate = b[2] >> 4;
    let rate = (b[2] >> 2) & 3;
    if version == 1 || bitrate == 15 || rate == 3 {
        return Err(());
    }
    Ok(true)
}

/// Which format a file is, or why it cannot play.
pub fn sniff(b: &[u8]) -> Result<Format, String> {
    if b.is_empty() {
        return Err("empty file".into());
    }
    let at = |i: usize, s: &[u8]| b.len() >= i + s.len() && &b[i..i + s.len()] == s;
    if (at(0, b"RIFF") || at(0, b"RIFX") || at(0, b"RF64")) && at(8, b"WAVE") {
        return Ok(Format::Wav);
    }
    // Sony Wave64: the "riff" GUID
    if at(0, &[0x72, 0x69, 0x66, 0x66, 0x2E, 0x91, 0xCF, 0x11]) {
        return Ok(Format::Wav);
    }
    if at(0, b"fLaC") {
        return Ok(Format::Flac);
    }
    if at(0, b"OggS") {
        // the first page's first packet names the codec
        if b.len() < 27 {
            return Err(format!("bad Ogg file {KINDS}"));
        }
        let p = 27 + b[26] as usize;
        let codec = |s: &[u8]| at(p, s);
        return if codec(b"\x01vorbis") {
            Ok(Format::Vorbis)
        } else if codec(b"OpusHead") {
            Err(format!("Opus is not supported {KINDS}"))
        } else if codec(b"\x7fFLAC") {
            Err(format!("FLAC in Ogg is not supported: send the .flac file {KINDS}"))
        } else if codec(b"Speex   ") {
            Err(format!("Speex is not supported {KINDS}"))
        } else {
            Err(format!("unknown Ogg codec {KINDS}"))
        };
    }
    if at(4, b"ftyp") {
        return Err(format!("MP4/M4A (AAC or ALAC) is not supported {KINDS}"));
    }
    if at(0, b"ADIF") {
        return Err(format!("AAC is not supported {KINDS}"));
    }
    if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        return Err(format!("AIFF is not supported {KINDS}"));
    }
    if at(0, b"caff") {
        return Err(format!("CAF is not supported {KINDS}"));
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        return Err(format!("WebM/Matroska is not supported {KINDS}"));
    }
    if at(0, b"ID3") && b.len() >= 10 {
        // an ID3v2 tag: a synchsafe size, then the audio (most often MP3; AAC can carry one too)
        let size = b[6..10].iter().fold(0usize, |n, &x| (n << 7) | (x & 0x7F) as usize);
        let footer = if b[5] & 0x10 != 0 { 10 } else { 0 };
        let rest = 10usize.saturating_add(size).saturating_add(footer);
        return match b.get(rest..).map(mpeg_sync) {
            Some(Ok(false)) => Err(format!("AAC is not supported {KINDS}")),
            _ => Ok(Format::Mp3),
        };
    }
    match mpeg_sync(b) {
        Ok(true) => Ok(Format::Mp3),
        Ok(false) => Err(format!("AAC is not supported {KINDS}")),
        Err(()) => Err(format!("unknown file format {KINDS}")),
    }
}

/// A decoder over a file's bytes (which it keeps alive). Not thread-safe on its own: it is used by
/// one thread at a time, behind a lock.
pub struct Decoder {
    dec: *mut c_void,
    /// 1 or 2: a file with more channels is mixed down to stereo by the decoder.
    pub channels: usize,
    /// The file's own channel count (what decoding costs scales with).
    pub native_channels: usize,
    pub rate: u32,
    // dropped after `dec` is closed (Drop runs before the fields are dropped)
    _bytes: Arc<Vec<u8>>,
}

// The C decoder has no thread affinity; the Rust side never uses one from two threads at once.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn open(bytes: Arc<Vec<u8>>, format: Format) -> Result<Decoder, String> {
        if bytes.is_empty() {
            return Err("empty file".into());
        }
        let mut dec: *mut c_void = std::ptr::null_mut();
        let (mut ch, mut native, mut rate): (c_uint, c_uint, c_uint) = (0, 0, 0);
        let r = unsafe {
            ga_dec_open(
                bytes.as_ptr() as *const c_void,
                bytes.len(),
                format.code(),
                &mut dec,
                &mut ch,
                &mut native,
                &mut rate,
            )
        };
        if r != 0 || dec.is_null() {
            return Err(format!("bad {} file (it does not decode)", format.name()));
        }
        let d = Decoder { dec, channels: ch as usize, native_channels: native as usize, rate, _bytes: bytes };
        if !(1..=2).contains(&d.channels) || rate == 0 {
            return Err(format!("bad {} file (it does not decode)", format.name()));
        }
        Ok(d)
    }

    /// The length the decoder reports, in frames (0 when it does not know).
    pub fn length(&mut self) -> u64 {
        unsafe { ga_dec_length(self.dec) }
    }

    /// Reads up to `out.len() / channels` frames; Ok(0) at the end.
    pub fn read(&mut self, out: &mut [f32]) -> Result<usize, i32> {
        let frames = out.len() / self.channels.max(1);
        if frames == 0 {
            return Ok(0);
        }
        let n = unsafe { ga_dec_read(self.dec, out.as_mut_ptr(), frames as c_ulonglong) };
        if n < 0 {
            Err(n as i32)
        } else {
            Ok((n as usize).min(frames))
        }
    }

    pub fn seek(&mut self, frame: u64) -> Result<(), i32> {
        match unsafe { ga_dec_seek(self.dec, frame) } {
            0 => Ok(()),
            e => Err(e),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ga_dec_close(self.dec) };
    }
}

/// Keeps a decoded sample in range: non-finite values become silence, the rest is clipped to -1..1.
#[inline]
pub fn sane(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs() {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        assert_eq!(sniff(&wav), Ok(Format::Wav));
        wav[..4].copy_from_slice(b"RF64");
        assert_eq!(sniff(&wav), Ok(Format::Wav));
        assert_eq!(sniff(b"fLaC\0\0\0\x22"), Ok(Format::Flac));
        let ogg = |packet: &[u8]| {
            let mut v = b"OggS".to_vec();
            v.extend([0u8; 22]);
            v.push(1); // one segment
            v.push(packet.len() as u8);
            v.extend(packet);
            v
        };
        assert_eq!(sniff(&ogg(b"\x01vorbis\0\0\0\0")), Ok(Format::Vorbis));
        assert!(sniff(&ogg(b"OpusHead\x01\x02")).unwrap_err().starts_with("Opus is not supported"));
        assert!(sniff(&ogg(b"\x7fFLAC\x01\0")).unwrap_err().starts_with("FLAC in Ogg"));
        assert!(sniff(&ogg(b"theora")).unwrap_err().starts_with("unknown Ogg codec"));
        assert!(sniff(b"OggS").unwrap_err().starts_with("bad Ogg"));
        // MPEG-1 layer III, 128 kbit/s, 44.1 kHz
        assert_eq!(sniff(&[0xFF, 0xFB, 0x90, 0x64, 0, 0]), Ok(Format::Mp3));
        // ADTS AAC
        assert!(sniff(&[0xFF, 0xF1, 0x50, 0x80, 0, 0]).unwrap_err().starts_with("AAC is not supported"));
        // ID3 then MP3, ID3 then AAC
        let mut id3 = b"ID3\x04\0\0\0\0\0\x02xx".to_vec();
        id3.extend([0xFF, 0xFB, 0x90, 0x64]);
        assert_eq!(sniff(&id3), Ok(Format::Mp3));
        let mut id3aac = b"ID3\x04\0\0\0\0\0\x02xx".to_vec();
        id3aac.extend([0xFF, 0xF1, 0x50, 0x80]);
        assert!(sniff(&id3aac).unwrap_err().starts_with("AAC"));
        assert_eq!(sniff(b"ID3\x04\0\0\x7f\x7f\x7f\x7f"), Ok(Format::Mp3), "a tag past the end: let MP3 try");
        assert!(sniff(b"\0\0\0\x20ftypM4A ").unwrap_err().starts_with("MP4/M4A"));
        assert!(sniff(b"FORM\0\0\0\0AIFF").unwrap_err().starts_with("AIFF"));
        assert_eq!(sniff(b"").unwrap_err(), "empty file");
        for junk in [&b"hello world"[..], &[0xFF, 0xFF, 0xFF, 0xFF], &[0xFF], &[0u8; 64]] {
            assert!(sniff(junk).unwrap_err().starts_with("unknown file format"), "{junk:?}");
        }
    }

    #[test]
    fn sane_samples() {
        assert_eq!(sane(0.5), 0.5);
        assert_eq!(sane(3.0), 1.0);
        assert_eq!(sane(-3.0), -1.0);
        assert_eq!(sane(f32::NAN), 0.0);
        assert_eq!(sane(f32::INFINITY), 0.0);
    }
}
