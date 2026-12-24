//! Compiles the miniaudio device shim (csrc/ga_device.c, with the vendored miniaudio/miniaudio.h)
//! into a static library that ends up inside this crate's staticlib.
//!
//! miniaudio's run-time linking stays on: Core Audio, PulseAudio and ALSA are opened with dlopen
//! when a device opens, so nothing audio-related is linked here.

fn main() {
    println!("cargo:rerun-if-changed=csrc/ga_device.c");
    println!("cargo:rerun-if-changed=miniaudio/miniaudio.h");

    let mut build = cc::Build::new();
    build
        .file("csrc/ga_device.c")
        .include("miniaudio")
        .warnings(false)
        .opt_level(2)
        // Keep miniaudio's symbols inside the module's plugin library.
        .flag_if_supported("-fvisibility=hidden");
    build.compile("ga_device");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        // dlopen, threads and libm for miniaudio (one libc since glibc 2.34; harmless before).
        println!("cargo:rustc-link-lib=dylib=dl");
        println!("cargo:rustc-link-lib=dylib=pthread");
        println!("cargo:rustc-link-lib=dylib=m");
    }
}
