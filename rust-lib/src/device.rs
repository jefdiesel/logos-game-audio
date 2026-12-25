//! The playback device: one stereo f32 stream through the C shim (csrc/ga_device.c), opened at the
//! output's native rate.
//!
//! Opening tries the real backends, then miniaudio's null backend; if even that fails, a plain
//! thread stands in for the device ("no-device mode"), so every call still works and `frames`
//! still counts. The device runs only while something plays: it starts on play()/song()/track() and
//! stops after [`IDLE_STOP_MS`] without a sounding voice (a running stream keeps a Mac from idle sleep).
//!
//! The rate is fixed by the first open: a device that will not start later is replaced by the null
//! backend (or no-device mode) at that same rate, so voices made for it keep their pitch.

use std::ffi::{c_int, c_uint, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::mixer::Mixer;

/// The null backend's native rate, and the rate of no-device mode and of the tests' detached engine.
pub const DEFAULT_RATE: u32 = 48000;
/// Stop the device after this long without a voice.
pub const IDLE_STOP_MS: u64 = 10_000;
const HOUSEKEEPING_MS: u64 = 100;

/// Open flags (csrc/ga_device.c).
pub const SKIP_REAL: c_int = 1;
pub const SKIP_NULL: c_int = 2;

type FillFn = extern "C" fn(*mut c_void, *mut f32, c_uint, c_uint);

extern "C" {
    fn ga_open(
        flags: c_int,
        rate: c_uint,
        fill: FillFn,
        user: *mut c_void,
        out_dev: *mut *mut c_void,
        out_backend: *mut c_int,
        out_rate: *mut c_uint,
    ) -> c_int;
    fn ga_start(dev: *mut c_void) -> c_int;
    fn ga_stop(dev: *mut c_void) -> c_int;
    fn ga_is_started(dev: *mut c_void) -> c_int;
    fn ga_close(dev: *mut c_void);
}

/// Locks a mutex, taking the data over from a panicked holder rather than failing.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Milliseconds since the engine started (or a hand-set time, in tests).
#[derive(Clone)]
pub enum Clock {
    Real(Instant),
    #[allow(dead_code)]
    Manual(Arc<AtomicU64>),
}

impl Clock {
    pub fn now_ms(&self) -> u64 {
        match self {
            Clock::Real(t0) => t0.elapsed().as_millis() as u64,
            Clock::Manual(t) => t.load(Ordering::SeqCst),
        }
    }
}

/// What the audio side shares with the control side.
pub struct Shared {
    pub mixer: std::sync::Mutex<Mixer>,
    /// Device frames rendered so far (or skipped on a busy lock): proof that the callback runs.
    pub frames: AtomicU64,
    pub clock: Clock,
}

impl Shared {
    pub fn new(clock: Clock) -> Shared {
        Shared { mixer: std::sync::Mutex::new(Mixer::new()), frames: AtomicU64::new(0), clock }
    }

    /// One device buffer. A busy lock means silence for this buffer, never a wait.
    pub fn render(&self, out: &mut [f32], channels: usize) {
        let channels = channels.max(1);
        self.frames.fetch_add((out.len() / channels) as u64, Ordering::Relaxed);
        let now = self.clock.now_ms();
        match self.mixer.try_lock() {
            Ok(mut m) => m.render(out, channels, now),
            Err(TryLockError::Poisoned(p)) => p.into_inner().render(out, channels, now),
            Err(TryLockError::WouldBlock) => out.iter_mut().for_each(|s| *s = 0.0),
        }
    }
}

extern "C" fn fill(user: *mut c_void, out: *mut f32, frames: c_uint, channels: c_uint) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user.is_null() || out.is_null() || channels == 0 {
            return;
        }
        let shared = unsafe { &*(user as *const Shared) };
        let n = frames as usize * channels as usize;
        let buf = unsafe { std::slice::from_raw_parts_mut(out, n) };
        shared.render(buf, channels as usize);
    }));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Null,
    CoreAudio,
    PulseAudio,
    Alsa,
    Other,
}

impl Backend {
    fn from_code(code: c_int) -> Backend {
        match code {
            0 => Backend::Null,
            1 => Backend::CoreAudio,
            2 => Backend::PulseAudio,
            3 => Backend::Alsa,
            _ => Backend::Other,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Backend::Null => "null",
            Backend::CoreAudio => "coreaudio",
            Backend::PulseAudio => "pulseaudio",
            Backend::Alsa => "alsa",
            Backend::Other => "other",
        }
    }
}

/// A miniaudio device, owning one reference to `Shared` (handed to the callback as `user`).
struct Device {
    dev: *mut c_void,
    user: *const Shared,
}

// The device handle is used under the Output mutex only; miniaudio allows start/stop/uninit from
// any thread but the callback's own.
unsafe impl Send for Device {}

impl Device {
    /// Opens at `rate`, or at the native rate when `rate` is 0.
    fn open(shared: &Arc<Shared>, flags: c_int, rate: u32) -> Option<(Device, Backend, u32)> {
        let user = Arc::into_raw(Arc::clone(shared));
        let mut dev: *mut c_void = std::ptr::null_mut();
        let mut backend: c_int = 0;
        let mut got: c_uint = 0;
        let r = unsafe { ga_open(flags, rate, fill, user as *mut c_void, &mut dev, &mut backend, &mut got) };
        if r != 0 || dev.is_null() || got == 0 {
            unsafe { drop(Arc::from_raw(user)) };
            return None;
        }
        Some((Device { dev, user }, Backend::from_code(backend), got))
    }

    fn start(&self) -> bool {
        unsafe { ga_start(self.dev) == 0 }
    }

    fn stop(&self) {
        unsafe {
            ga_stop(self.dev);
        }
    }

    fn is_started(&self) -> bool {
        unsafe { ga_is_started(self.dev) != 0 }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            ga_close(self.dev);
            // The callback can no longer run: release its reference.
            drop(Arc::from_raw(self.user));
        }
    }
}

/// No-device mode: a thread that pulls the mix at the device rate, like the null backend does.
struct Simulated {
    running: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Simulated {
    fn spawn(shared: &Arc<Shared>, rate: u32) -> Simulated {
        let running = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        let (r, q, s) = (Arc::clone(&running), Arc::clone(&quit), Arc::clone(shared));
        let thread = std::thread::Builder::new()
            .name("game_audio-nodevice".into())
            .spawn(move || {
                let rate = rate.max(1000);
                let chunk = (rate / 100) as usize; // 10 ms
                let mut buf = vec![0.0f32; chunk * 2];
                let mut last = Instant::now();
                let mut owed = 0.0f64;
                while !q.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                    let now = Instant::now();
                    if !r.load(Ordering::SeqCst) {
                        last = now;
                        owed = 0.0;
                        continue;
                    }
                    owed += now.duration_since(last).as_secs_f64() * rate as f64;
                    last = now;
                    while owed >= chunk as f64 {
                        s.render(&mut buf, 2);
                        owed -= chunk as f64;
                    }
                }
            })
            .ok();
        Simulated { running, quit, thread }
    }
}

impl Drop for Simulated {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Sink {
    Device(Device),
    Simulated(Simulated),
    /// Only between closing a failed device and opening the next one.
    Closed,
}

struct OutputState {
    sink: Sink,
    backend: Backend,
    rate: u32,
    idle_since: Option<u64>,
}

impl OutputState {
    fn started(&self) -> bool {
        match &self.sink {
            Sink::Device(d) => d.is_started(),
            Sink::Simulated(s) => s.running.load(Ordering::SeqCst),
            Sink::Closed => false,
        }
    }

    fn stop(&mut self) {
        match &self.sink {
            Sink::Device(d) => d.stop(),
            Sink::Simulated(s) => s.running.store(false, Ordering::SeqCst),
            Sink::Closed => {}
        }
    }
}

/// Opens the device at `rate` (0: the native rate of whatever opens), else the null backend, else
/// no-device mode.
fn open_sink(shared: &Arc<Shared>, flags: c_int, rate: u32) -> (Sink, Backend, u32) {
    if let Some((d, b, r)) = Device::open(shared, flags, rate) {
        return (Sink::Device(d), b, r);
    }
    if flags & SKIP_REAL == 0 {
        if let Some((d, b, r)) = Device::open(shared, flags | SKIP_REAL, rate) {
            return (Sink::Device(d), b, r);
        }
    }
    let rate = if rate == 0 { DEFAULT_RATE } else { rate };
    (Sink::Simulated(Simulated::spawn(shared, rate)), Backend::Null, rate)
}

/// The device plus the housekeeping thread (keep-alive expiry, dropping finished voices, idle stop).
pub struct Output {
    state: Arc<std::sync::Mutex<OutputState>>,
    quit: Arc<AtomicBool>,
    house: Option<JoinHandle<()>>,
    flags: c_int,
}

impl Output {
    pub fn open(shared: &Arc<Shared>, flags: c_int) -> Output {
        let (sink, backend, rate) = open_sink(shared, flags, 0);
        let state = Arc::new(std::sync::Mutex::new(OutputState { sink, backend, rate, idle_since: None }));
        let quit = Arc::new(AtomicBool::new(false));
        let (st, q, sh) = (Arc::clone(&state), Arc::clone(&quit), Arc::clone(shared));
        let house = std::thread::Builder::new()
            .name("game_audio-house".into())
            .spawn(move || {
                while !q.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(HOUSEKEEPING_MS));
                    let _ = catch_unwind(AssertUnwindSafe(|| housekeeping(&st, &sh)));
                }
            })
            .ok();
        Output { state, quit, house, flags }
    }

    pub fn backend(&self) -> Backend {
        lock(&self.state).backend
    }

    pub fn rate(&self) -> u32 {
        lock(&self.state).rate
    }

    /// Makes sure the device runs (something was just started). A real device that will not start
    /// is swapped for the null backend, then for no-device mode.
    pub fn wake(&self, shared: &Arc<Shared>) {
        let mut st = lock(&self.state);
        st.idle_since = None;
        if st.started() {
            return;
        }
        let ok = match &st.sink {
            Sink::Device(d) => d.start(),
            Sink::Simulated(s) => {
                s.running.store(true, Ordering::SeqCst);
                true
            }
            Sink::Closed => false,
        };
        if ok {
            return;
        }
        // The device would not start: close it, then the null backend, then no-device mode, all at
        // the rate already reported.
        drop(std::mem::replace(&mut st.sink, Sink::Closed));
        let rate = st.rate;
        let (sink, backend, _) = open_sink(shared, self.flags | SKIP_REAL, rate);
        st.sink = sink;
        st.backend = backend;
        let ok = match &st.sink {
            Sink::Device(d) => d.start(),
            Sink::Simulated(s) => {
                s.running.store(true, Ordering::SeqCst);
                true
            }
            Sink::Closed => false,
        };
        if !ok {
            drop(std::mem::replace(&mut st.sink, Sink::Closed));
            let s = Simulated::spawn(shared, rate);
            s.running.store(true, Ordering::SeqCst);
            st.sink = Sink::Simulated(s);
            st.backend = Backend::Null;
        }
    }

    pub fn started(&self) -> bool {
        lock(&self.state).started()
    }
}

fn housekeeping(state: &std::sync::Mutex<OutputState>, shared: &Shared) {
    // Output lock first, then the mixer: wake() adds its voice before it takes the Output lock,
    // so a stop decided here can never strand a voice that was just started.
    let mut st = lock(state);
    let now = shared.clock.now_ms();
    let (active, trash) = {
        let mut m = lock(&shared.mixer);
        m.tick(now);
        (m.sounding() > 0, m.take_trash())
    };
    drop(trash);
    if active {
        st.idle_since = None;
        return;
    }
    if !st.started() {
        st.idle_since = None;
        return;
    }
    let since = *st.idle_since.get_or_insert(now);
    if now.saturating_sub(since) >= IDLE_STOP_MS {
        st.stop();
        st.idle_since = None;
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        if let Some(t) = self.house.take() {
            let _ = t.join();
        }
        let mut st = lock(&self.state);
        st.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames_rise(out: &Output, shared: &Arc<Shared>) -> bool {
        out.wake(shared);
        let before = shared.frames.load(Ordering::SeqCst);
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(20));
            if shared.frames.load(Ordering::SeqCst) > before + 2000 {
                return true;
            }
        }
        false
    }

    #[test]
    fn default_open_works() {
        let shared = Arc::new(Shared::new(Clock::Real(Instant::now())));
        let out = Output::open(&shared, 0);
        let b = out.backend();
        assert!(["coreaudio", "pulseaudio", "alsa", "null"].contains(&b.name()), "{b:?}");
        let rate = out.rate();
        assert!((8000..=384_000).contains(&rate), "native rate {rate}");
        assert!(frames_rise(&out, &shared), "the {} callback runs", b.name());
        eprintln!("default backend on this machine: {} at {rate} Hz", b.name());
    }

    #[test]
    fn null_backend_fallback() {
        // the real backends "fail" (skipped): the null backend opens and its callback runs
        let shared = Arc::new(Shared::new(Clock::Real(Instant::now())));
        let out = Output::open(&shared, SKIP_REAL);
        assert_eq!(out.backend(), Backend::Null);
        assert_eq!(out.rate(), DEFAULT_RATE, "the null backend's native rate");
        assert!(!out.started(), "opened, not started");
        assert!(frames_rise(&out, &shared));
        assert!(matches!(lock(&out.state).sink, Sink::Device(_)), "a miniaudio null device");
    }

    #[test]
    fn no_device_mode() {
        // nothing opens at all: the stand-in thread still pulls the mix
        let shared = Arc::new(Shared::new(Clock::Real(Instant::now())));
        let out = Output::open(&shared, SKIP_REAL | SKIP_NULL);
        assert_eq!(out.backend(), Backend::Null);
        assert!(matches!(lock(&out.state).sink, Sink::Simulated(_)));
        assert!(frames_rise(&out, &shared));
    }

    #[test]
    fn fallbacks_keep_the_rate() {
        // after the first open, the null backend and no-device mode come up at the rate in use
        let shared = Arc::new(Shared::new(Clock::Real(Instant::now())));
        let (sink, backend, rate) = open_sink(&shared, SKIP_REAL, 44100);
        assert_eq!((backend, rate), (Backend::Null, 44100));
        assert!(matches!(sink, Sink::Device(_)));
        drop(sink);
        let (sink, backend, rate) = open_sink(&shared, SKIP_REAL | SKIP_NULL, 44100);
        assert_eq!((backend, rate), (Backend::Null, 44100));
        assert!(matches!(sink, Sink::Simulated(_)));
    }

    #[test]
    fn idle_device_stops() {
        let t = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(Shared::new(Clock::Manual(Arc::clone(&t))));
        let out = Output::open(&shared, SKIP_REAL);
        out.wake(&shared);
        assert!(out.started());
        std::thread::sleep(Duration::from_millis(300));
        t.store(IDLE_STOP_MS / 2, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        assert!(out.started(), "not idle long enough yet");
        t.store(IDLE_STOP_MS * 2, Ordering::SeqCst);
        for _ in 0..30 {
            if !out.started() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!out.started(), "stopped after {IDLE_STOP_MS} ms without a voice");
        out.wake(&shared);
        assert!(out.started(), "and starts again");
    }
}
