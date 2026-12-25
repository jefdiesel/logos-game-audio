#![no_main]

// VORBIS files through beginFile, append, end and playback (src/lib.rs: file).
libfuzzer_sys::fuzz_target!(|data: &[u8]| game_audio_fuzz::file(data, game_audio_fuzz::Kind::Vorbis));
