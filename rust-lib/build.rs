//! Compiles the C side (csrc/: miniaudio and stb_vorbis in ga_ma.c, the device shim in ga_device.c, the
//! decoder shim in ga_decode.c, all with csrc/ga_config.h) into a static library that ends up inside
//! this crate's staticlib.
//!
//! miniaudio's run-time linking stays on: Core Audio, PulseAudio and ALSA are opened with dlopen
//! when a device opens, so nothing audio-related is linked here.

fn main() {
    for f in [
        "csrc/ga_config.h",
        "csrc/ga_ma.c",
        "csrc/ga_device.c",
        "csrc/ga_decode.c",
        "miniaudio/miniaudio.h",
        "stb_vorbis/stb_vorbis.c",
    ] {
        println!("cargo:rerun-if-changed={f}");
    }

    let mut build = cc::Build::new();
    build
        .file("csrc/ga_ma.c")
        .file("csrc/ga_device.c")
        .file("csrc/ga_decode.c")
        .include("csrc")
        .include("miniaudio")
        .include("stb_vorbis")
        .warnings(false)
        // Hide every C definition, not only the MA_API ones (unlike the visibility pragma, the flag
        // leaves the extern declarations of libc functions alone), and make miniaudio's global
        // spinlock (ma_atomic_global_lock, defined without MA_API) a plain definition rather than a
        // common symbol. Plain .flag(): flag_if_supported's probe fails in the nix build and drops them.
        .flag("-fvisibility=hidden")
        .flag("-fno-common")
        .opt_level(2);
    build.compile("ga_device");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        // dlopen, threads and libm for miniaudio and stb_vorbis (one libc since glibc 2.34; harmless before).
        println!("cargo:rustc-link-lib=dylib=dl");
        println!("cargo:rustc-link-lib=dylib=pthread");
        println!("cargo:rustc-link-lib=dylib=m");
    }
}
