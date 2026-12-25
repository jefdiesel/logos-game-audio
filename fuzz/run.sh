#!/bin/bash
# The game_audio fuzz harness (see README.md). Runs from anywhere; works on stable Rust.
#   ./run.sh build                         build the targets (C under ASan + UBSan, libFuzzer coverage)
#   ./run.sh seeds                         make the seed files (needs ffmpeg, flac and lame; libsndfile)
#   ./run.sh run <target> <seconds> [libFuzzer flags]
#                                          fuzz one target (file_wav, file_flac, file_mp3, file_vorbis, pcm)
#   ./run.sh replay <target> <files...>    run inputs once through the sanitized build
#   ./run.sh time <target> <files...>      run inputs once through a plain build (no sanitizers), with
#                                          the 2 s line for one call
#   ./run.sh asan-tests [test filter]      the module's cargo tests with the C side under ASan + UBSan
#                                          (needs ../logos-rust-sdk-src, as the module's README says)
set -eu
F=$(cd "$(dirname "$0")" && pwd)
HOST=$(rustc -vV | sed -n 's/^host: //p')
OUT=${GA_FUZZ_OUT:-$F/out}
COV="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=4 -Cllvm-args=-sanitizer-coverage-inline-8bit-counters -Cllvm-args=-sanitizer-coverage-pc-table -Cllvm-args=-sanitizer-coverage-trace-compares"
CHECKS="--cfg fuzzing -Cdebug-assertions -Coverflow-checks -Cforce-frame-pointers=yes"
export ASAN_OPTIONS=${ASAN_OPTIONS:-abort_on_error=1:detect_leaks=0:allocator_may_return_null=0:detect_stack_use_after_return=0}
export UBSAN_OPTIONS=${UBSAN_OPTIONS:-print_stacktrace=1}
LIBFUZZER_DEFAULTS="-timeout=20 -rss_limit_mb=2048 -malloc_limit_mb=256 -max_len=65536 -detect_leaks=0 -print_final_stats=1"

build() {
  (cd "$F" && RUSTFLAGS="$COV $CHECKS" CARGO_TARGET_DIR=$OUT/target cargo build --release --target "$HOST" --bins)
}

case "${1:-}" in
  build) build ;;
  seeds) python3 "$F/make_seeds.py" "$OUT/seeds" ;;
  run)
    t=$2; secs=$3; shift 3
    build
    mkdir -p "$OUT/corpus/$t" "$OUT/artifacts/$t"
    seeds=$OUT/seeds/$t
    [ -d "$seeds" ] || seeds=
    dict=$F/dicts/${t#file_}.dict
    [ -f "$dict" ] && dict="-dict=$dict" || dict=
    # under the sanitizers a call runs several times slower: an input over this line is re-timed with `time`
    GA_FUZZ_SLOW_MS=${GA_FUZZ_SLOW_MS:-10000} "$OUT/target/$HOST/release/$t" $LIBFUZZER_DEFAULTS $dict \
      -max_total_time="$secs" -artifact_prefix="$OUT/artifacts/$t/" "$@" "$OUT/corpus/$t" $seeds
    ;;
  replay)
    t=$2; shift 2
    build
    GA_FUZZ_SLOW_MS=${GA_FUZZ_SLOW_MS:-10000} "$OUT/target/$HOST/release/$t" $LIBFUZZER_DEFAULTS -runs=1 "$@"
    ;;
  time)
    t=$2; shift 2
    (cd "$F" && GA_FUZZ_NOSAN=1 RUSTFLAGS="$CHECKS" CARGO_TARGET_DIR=$OUT/target-plain cargo build --release --target "$HOST" --bins)
    for f in "$@"; do
      start=$(python3 -c 'import time; print(time.time())')
      log=$(GA_FUZZ_SLOW_MS=2000 "$OUT/target-plain/$HOST/release/$t" -runs=1 "$f" 2>&1) && how=ok || how="exit $?"
      why=$(printf '%s\n' "$log" | grep -m1 -E "game_audio fuzz|Assertion|runtime error|panicked" || true)
      python3 -c "import time,sys; print('%.3f s  %s  %s %s' % (time.time() - $start, sys.argv[1], sys.argv[2], sys.argv[3]))" "$f" "$how" "$why"
    done
    ;;
  asan-tests)
    shift
    rt=$(clang -print-resource-dir)/lib/darwin
    # UBSan stops at its first report unless GA_FUZZ_UBSAN=recover
    fatal=-fno-sanitize-recover=undefined
    [ "${GA_FUZZ_UBSAN:-}" = recover ] && fatal=
    (cd "$F/.." && CFLAGS="-fsanitize=address,undefined $fatal -fno-omit-frame-pointer -g" \
      RUSTFLAGS="-Clink-arg=$rt/libclang_rt.asan_osx_dynamic.dylib -Clink-arg=-Wl,-rpath,$rt" \
      CARGO_TARGET_DIR=$OUT/target-asan-tests cargo test --manifest-path rust-lib/Cargo.toml --target "$HOST" -- "$@")
    ;;
  *) sed -n '2,12p' "$0"; exit 2 ;;
esac
