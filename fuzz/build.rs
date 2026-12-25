//! Compiles the module's C side (../rust-lib/csrc: miniaudio, stb_vorbis and the shims) for the
//! fuzz targets: with AddressSanitizer, UndefinedBehaviorSanitizer and libFuzzer's coverage
//! instrumentation, so the decoders are both checked and explored.
//!
//! The Rust code gets its coverage from the RUSTFLAGS in run.sh; the ASan runtime that this
//! link pulls in also replaces malloc, so the Rust buffers the C code writes into have redzones too.
//!
//! GA_FUZZ_NOSAN=1 builds the C plainly (no sanitizers, no coverage): run.sh's `time` mode uses
//! it to measure a slow input as the module would run it.
//! GA_FUZZ_UBSAN=recover lets UBSan report and go on, to survey its reports on a corpus.

fn main() {
    let lib = "../rust-lib";
    for f in ["csrc/ga_config.h", "csrc/ga_ma.c", "csrc/ga_device.c", "csrc/ga_decode.c", "miniaudio/miniaudio.h", "stb_vorbis/stb_vorbis.c"] {
        println!("cargo:rerun-if-changed={lib}/{f}");
    }
    println!("cargo:rerun-if-env-changed=GA_FUZZ_NOSAN");
    println!("cargo:rerun-if-env-changed=GA_FUZZ_UBSAN");

    let mut build = cc::Build::new();
    build
        .file(format!("{lib}/csrc/ga_ma.c"))
        .file(format!("{lib}/csrc/ga_device.c"))
        .file(format!("{lib}/csrc/ga_decode.c"))
        .include(format!("{lib}/csrc"))
        .include(format!("{lib}/miniaudio"))
        .include(format!("{lib}/stb_vorbis"))
        .warnings(false)
        .flag("-fvisibility=hidden")
        .flag("-fno-common")
        .flag("-fno-omit-frame-pointer")
        .debug(true)
        .opt_level(1);

    if std::env::var_os("GA_FUZZ_NOSAN").is_none() {
        build
            .flag("-fsanitize=address,undefined")
            .flag("-fsanitize-coverage=inline-8bit-counters,pc-table,trace-cmp");
        if std::env::var("GA_FUZZ_UBSAN").as_deref() != Ok("recover") {
            build.flag("-fno-sanitize-recover=undefined");
        }
    }
    let compiler = build.get_compiler();
    build.compile("ga_fuzz_c");

    if std::env::var_os("GA_FUZZ_NOSAN").is_none() {
        // rustc links with -nodefaultlibs, so the compiler driver adds no sanitizer runtime by
        // itself: name it. On macOS the ASan runtime also carries the UBSan handlers.
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
            let dir = std::process::Command::new(compiler.path())
                .arg("-print-resource-dir")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| format!("{}/lib/darwin", s.trim()))
                .expect("the C compiler's resource dir");
            println!("cargo:rustc-link-arg={dir}/libclang_rt.asan_osx_dynamic.dylib");
            println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
        } else {
            println!("cargo:rustc-link-arg=-fsanitize=address,undefined");
        }
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-lib=dylib=dl");
        println!("cargo:rustc-link-lib=dylib=pthread");
        println!("cargo:rustc-link-lib=dylib=m");
    }
}
