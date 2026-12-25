//! The resampler: a Kaiser-windowed sinc, as a polyphase table built for one (source rate, device rate)
//! pair on the control side. The mixer reads it in the device callback without allocating.
//!
//! For one output frame at source position `pos + frac` (frac in 1/2^32 of a frame), the taps are the
//! 2H source frames `pos-H+1 ..= pos+H`. The table holds PHASES+1 rows of 2H coefficients; a row is
//! picked by the top bits of `frac` and blended linearly with the next one by the bits below.
//!
//! The cutoff is ROLLOFF x the lower Nyquist of the two rates: for upsampling the source's (no images
//! above it), for downsampling the device's (no aliases). Each row is normalised to sum to 1, so a
//! constant stays exactly constant. When the source rate equals the device rate there is no kernel at
//! all: the mixer copies the samples.

/// Rows per source frame (2^PHASE_BITS).
pub const PHASE_BITS: u32 = 9;
pub const PHASES: usize = 1 << PHASE_BITS;
/// Zero crossings of the sinc on each side of the centre.
pub const ZEROS: f64 = 32.0;
/// The cutoff, as a fraction of the lower Nyquist.
pub const ROLLOFF: f64 = 0.94;
/// Kaiser window shape (about 100 dB of stopband).
pub const BETA: f64 = 10.0;
/// At most this many taps on each side: past a 4.7:1 downsampling ratio the filter keeps its cutoff
/// but gets fewer zero crossings (a wider transition) instead of more CPU.
pub const MAX_HALF: usize = 160;
pub const MAX_TAPS: usize = 2 * MAX_HALF;

pub struct Kernel {
    /// Taps on each side (H).
    pub half: usize,
    /// 2H.
    pub taps: usize,
    /// (PHASES + 1) rows of `taps` coefficients.
    coef: Box<[f32]>,
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// The modified Bessel function of the first kind, order 0 (power series).
fn bessel_i0(x: f64) -> f64 {
    let half = x / 2.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    for k in 1..200 {
        let f = half / k as f64;
        term *= f * f;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

impl Kernel {
    pub fn new(src: u32, dst: u32) -> Kernel {
        let (src, dst) = (src.max(1) as f64, dst.max(1) as f64);
        // 2 x the cutoff in cycles per source frame: 1.0 would be the source's Nyquist.
        let cutoff = ROLLOFF * (dst / src).min(1.0);
        let half = ((ZEROS / cutoff).ceil() as usize).clamp(2, MAX_HALF);
        let taps = 2 * half;
        let i0_beta = bessel_i0(BETA);
        let mut coef = vec![0f32; (PHASES + 1) * taps].into_boxed_slice();
        let mut row = vec![0f64; taps];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let mut sum = 0.0;
            for (k, v) in row.iter_mut().enumerate() {
                // distance from the output position to tap k, in source frames
                let t = frac + (half as f64 - 1.0 - k as f64);
                let x = t / half as f64;
                let w = if x.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0_beta };
                *v = cutoff * sinc(cutoff * t) * w;
                sum += *v;
            }
            for (k, v) in row.iter().enumerate() {
                coef[p * taps + k] = (v / sum) as f32;
            }
        }
        Kernel { half, taps, coef }
    }

    /// The coefficients for a position `frac` (1/2^32 of a frame) past a source frame, into `out`
    /// (at least `taps` long).
    #[inline]
    pub fn coefs(&self, frac: u32, out: &mut [f32]) {
        let taps = self.taps;
        let p = (frac >> (32 - PHASE_BITS)) as usize;
        let w = ((frac >> (32 - PHASE_BITS - 16)) & 0xFFFF) as f32 * (1.0 / 65536.0);
        let a = &self.coef[p * taps..(p + 1) * taps];
        let b = &self.coef[(p + 1) * taps..(p + 2) * taps];
        for ((o, &x), &y) in out[..taps].iter_mut().zip(a).zip(b) {
            *o = x + (y - x) * w;
        }
    }
}

/// A sample type the mixer reads: PCM16 or f32.
pub trait Sample: Copy {
    /// The sample as f32, in the type's own scale (PCM16: -32768..32767).
    fn f(self) -> f32;
    /// What turns the type's scale into -1..1.
    const SCALE: f32;
}

impl Sample for i16 {
    #[inline]
    fn f(self) -> f32 {
        self as f32
    }
    const SCALE: f32 = 1.0 / 32768.0;
}

impl Sample for f32 {
    #[inline]
    fn f(self) -> f32 {
        self
    }
    const SCALE: f32 = 1.0;
}

/// One output frame: the coefficients `c` over the source frames `x` (interleaved, `ch` 1 or 2,
/// `c.len()` frames). Mono comes back on both sides.
#[inline]
pub fn dot<T: Sample>(c: &[f32], x: &[T], ch: usize) -> (f32, f32) {
    if ch == 1 {
        let mut s = 0.0f32;
        for (&k, &v) in c.iter().zip(x) {
            s += k * v.f();
        }
        let s = s * T::SCALE;
        (s, s)
    } else {
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for (&k, f) in c.iter().zip(x.chunks_exact(2)) {
            l += k * f[0].f();
            r += k * f[1].f();
        }
        (l * T::SCALE, r * T::SCALE)
    }
}

/// The step through the source for one device frame: (whole frames, fraction in 1/2^32).
pub fn step(src: u32, dst: u32) -> (u64, u32) {
    let s = ((src as u128) << 32) / dst.max(1) as u128;
    ((s >> 32) as u64, s as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_sum_to_one_and_mirror() {
        for (src, dst) in [(22050u32, 48000u32), (44100, 48000), (96000, 48000), (8000, 44100), (192000, 8000)] {
            let k = Kernel::new(src, dst);
            assert!(k.half >= 2 && k.half <= MAX_HALF, "{src}->{dst}: {}", k.half);
            let mut c = vec![0f32; k.taps];
            for frac in [0u32, 1 << 31, 0x1234_5678, u32::MAX] {
                k.coefs(frac, &mut c);
                let sum: f32 = c.iter().sum();
                assert!((sum - 1.0).abs() < 1e-4, "{src}->{dst} frac {frac}: {sum}");
            }
            // half a frame past: the kernel is symmetric about the middle
            k.coefs(1 << 31, &mut c);
            for i in 0..k.half {
                assert!((c[i] - c[k.taps - 1 - i]).abs() < 1e-6, "{src}->{dst} tap {i}");
            }
        }
        assert_eq!(Kernel::new(192000, 8000).half, MAX_HALF, "a steep downsampling ratio is capped");
        assert_eq!(Kernel::new(22050, 48000).half, 35);
    }

    #[test]
    fn at_a_source_frame_the_centre_tap_dominates() {
        let k = Kernel::new(44100, 48000);
        let mut c = vec![0f32; k.taps];
        k.coefs(0, &mut c);
        let centre = c[k.half - 1];
        assert!(centre > 0.9, "{centre}");
        assert!(c.iter().enumerate().all(|(i, &v)| i == k.half - 1 || v.abs() < 0.2));
    }

    #[test]
    fn steps() {
        assert_eq!(step(48000, 48000), (1, 0));
        assert_eq!(step(24000, 48000), (0, 1 << 31));
        assert_eq!(step(96000, 48000), (2, 0));
        let (i, f) = step(44100, 48000);
        assert_eq!(i, 0);
        assert!(((f as f64) / 4294967296.0 - 0.91875).abs() < 1e-9);
    }

    #[test]
    fn dot_mono_and_stereo() {
        let c = [0.25f32, 0.5, 0.25];
        assert_eq!(dot(&c, &[4.0f32, 8.0, 4.0], 1), (6.0, 6.0));
        assert_eq!(dot(&c, &[4.0f32, 1.0, 8.0, 2.0, 4.0, 1.0], 2), (6.0, 1.5));
        let (l, _) = dot(&c, &[16384i16, 16384, 16384], 1);
        assert!((l - 0.5).abs() < 1e-6);
    }
}
