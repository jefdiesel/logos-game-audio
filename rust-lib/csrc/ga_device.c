/*
 * ga_device.c: the one playback device of game_audio, on miniaudio (vendored in ../miniaudio).
 *
 * The Rust side mixes; this file only opens a device and calls back into Rust for every buffer.
 * Only the device layer of miniaudio is compiled (no decoders, no engine), with four backends:
 * Core Audio (macOS), PulseAudio and ALSA (Linux) and the null backend, which is software only and
 * always opens. miniaudio's run-time linking is kept on, so the system audio libraries are loaded
 * with dlopen when a device opens and nothing audio-related is linked at build time.
 */

#define MA_NO_DECODING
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
#define MINIAUDIO_IMPLEMENTATION

/* miniaudio's functions and ga_* stay inside the module's plugin library: the Rust code links to
   ga_* statically, and nothing of this file is exported from the plugin. (MA_API decorates only
   functions in miniaudio.h, so this does not touch the system headers it includes.) */
#if defined(__GNUC__) || defined(__clang__)
#define MA_API __attribute__((visibility("hidden")))
#define GA_API __attribute__((visibility("hidden")))
#else
#define GA_API
#endif

#include "miniaudio.h"

#include <stdlib.h>
#include <string.h>

/* What the Rust side gives: fill `frames` interleaved f32 frames of `channels` channels. */
typedef void (*ga_fill_fn)(void *user, float *out, unsigned int frames, unsigned int channels);

/* Backend codes shared with src/device.rs. */
#define GA_BACKEND_NULL 0
#define GA_BACKEND_COREAUDIO 1
#define GA_BACKEND_PULSEAUDIO 2
#define GA_BACKEND_ALSA 3
#define GA_BACKEND_OTHER 9

/* Open flags: GA_SKIP_REAL tries only the null backend; GA_SKIP_NULL leaves it out (tests use both). */
#define GA_SKIP_REAL 1
#define GA_SKIP_NULL 2

typedef struct ga_dev {
    ma_device device; /* must not move after ma_device_init, hence the heap */
    ga_fill_fn fill;
    void *user;
} ga_dev;

static void ga_data_callback(ma_device *device, void *output, const void *input, ma_uint32 frames)
{
    ga_dev *g = (ga_dev *)device->pUserData;
    (void)input;
    if (g == NULL || g->fill == NULL || output == NULL) {
        return;
    }
    g->fill(g->user, (float *)output, (unsigned int)frames, (unsigned int)device->playback.channels);
}

static int ga_backend_code(ma_backend b)
{
    switch (b) {
        case ma_backend_null: return GA_BACKEND_NULL;
        case ma_backend_coreaudio: return GA_BACKEND_COREAUDIO;
        case ma_backend_pulseaudio: return GA_BACKEND_PULSEAUDIO;
        case ma_backend_alsa: return GA_BACKEND_ALSA;
        default: return GA_BACKEND_OTHER;
    }
}

/*
 * Opens (does not start) a stereo f32 playback device at `rate`. The real backends come first, in
 * miniaudio's order (Core Audio, PulseAudio, ALSA; the ones not built for this system fail at once),
 * then the null backend. Returns 0 and fills *out_dev, *out_backend and *out_rate, or a miniaudio
 * error code (negative) when nothing opened.
 */
GA_API int ga_open(int flags, unsigned int rate, ga_fill_fn fill, void *user, void **out_dev, int *out_backend,
            unsigned int *out_rate)
{
    ma_backend backends[4];
    ma_uint32 count = 0;
    ma_device_config config;
    ma_context_config context_config;
    ga_dev *g;
    ma_result result;

    if (out_dev == NULL || out_backend == NULL || out_rate == NULL || fill == NULL) {
        return MA_INVALID_ARGS;
    }
    *out_dev = NULL;
    if ((flags & GA_SKIP_REAL) == 0) {
        backends[count++] = ma_backend_coreaudio;
        backends[count++] = ma_backend_pulseaudio;
        backends[count++] = ma_backend_alsa;
    }
    if ((flags & GA_SKIP_NULL) == 0) {
        backends[count++] = ma_backend_null;
    }
    if (count == 0) {
        return MA_NO_BACKEND;
    }

    g = (ga_dev *)calloc(1, sizeof(ga_dev));
    if (g == NULL) {
        return MA_OUT_OF_MEMORY;
    }
    g->fill = fill;
    g->user = user;

    config = ma_device_config_init(ma_device_type_playback);
    config.playback.format = ma_format_f32;
    config.playback.channels = 2;
    config.sampleRate = rate;
    config.dataCallback = ga_data_callback;
    config.pUserData = g;

    context_config = ma_context_config_init();
    context_config.pulse.pApplicationName = "Logos Basecamp game audio";

    result = ma_device_init_ex(backends, count, &context_config, &config, &g->device);
    if (result != MA_SUCCESS) {
        free(g);
        return (int)result;
    }
    *out_dev = g;
    *out_backend = ga_backend_code(g->device.pContext->backend);
    *out_rate = (unsigned int)g->device.sampleRate;
    return 0;
}

GA_API int ga_start(void *dev)
{
    ga_dev *g = (ga_dev *)dev;
    if (g == NULL) {
        return MA_INVALID_ARGS;
    }
    if (ma_device_is_started(&g->device)) {
        return 0;
    }
    return (int)ma_device_start(&g->device);
}

GA_API int ga_stop(void *dev)
{
    ga_dev *g = (ga_dev *)dev;
    if (g == NULL) {
        return MA_INVALID_ARGS;
    }
    if (!ma_device_is_started(&g->device)) {
        return 0;
    }
    return (int)ma_device_stop(&g->device);
}

GA_API int ga_is_started(void *dev)
{
    ga_dev *g = (ga_dev *)dev;
    if (g == NULL) {
        return 0;
    }
    return ma_device_is_started(&g->device) ? 1 : 0;
}

/* Stops and frees the device; when it returns, the callback is not running and never runs again. */
GA_API void ga_close(void *dev)
{
    ga_dev *g = (ga_dev *)dev;
    if (g == NULL) {
        return;
    }
    ma_device_uninit(&g->device);
    free(g);
}
