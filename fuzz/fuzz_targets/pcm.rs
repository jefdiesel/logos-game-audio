#![no_main]

// PCM uploads through begin2, append, end and playback (src/lib.rs: pcm).
libfuzzer_sys::fuzz_target!(|data: &[u8]| game_audio_fuzz::pcm(data));
