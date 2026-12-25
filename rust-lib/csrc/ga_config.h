/*
 * ga_config.h: the one miniaudio configuration of game_audio, shared by every C file so that they all
 * agree on miniaudio's struct layouts.
 *
 * Built: the device layer (Core Audio, PulseAudio, ALSA and the null backend) and the decoders (WAV,
 * FLAC and MP3 from miniaudio itself, Ogg Vorbis from the vendored stb_vorbis). Not built: the encoders,
 * the generators, the resource manager, the node graph and the engine.
 *
 * miniaudio's run-time linking stays on: the system audio libraries are opened with dlopen when a
 * device opens, and nothing audio-related is linked at build time.
 */
#ifndef GA_CONFIG_H
#define GA_CONFIG_H

#define MA_NO_ENCODING
#define MA_NO_GENERATION
#define MA_NO_RESOURCE_MANAGER
#define MA_NO_NODE_GRAPH
#define MA_NO_ENGINE
#define MA_ENABLE_ONLY_SPECIFIC_BACKENDS
#define MA_ENABLE_COREAUDIO
#define MA_ENABLE_PULSEAUDIO
#define MA_ENABLE_ALSA
#define MA_ENABLE_NULL

/* miniaudio's functions, stb_vorbis and ga_* stay inside the module's plugin library: the Rust code links
   to ga_* statically, and nothing of the C code is exported from the plugin. (MA_API decorates only the
   functions in miniaudio.h, so this does not touch the system headers it includes.) */
#if defined(__GNUC__) || defined(__clang__)
#define MA_API __attribute__((visibility("hidden")))
#define GA_API __attribute__((visibility("hidden")))
#else
#define GA_API
#endif

#endif /* GA_CONFIG_H */
