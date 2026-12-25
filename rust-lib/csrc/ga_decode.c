/*
 * ga_decode.c: decoding sound files from memory with miniaudio's ma_decoder (WAV, FLAC and MP3 are
 * built into miniaudio; Ogg Vorbis is stb_vorbis, compiled in ga_ma.c).
 *
 * The Rust side sniffs the format from the file's first bytes and names it here, so the decoder never
 * guesses (miniaudio's own probing ends with a permissive MP3 probe). Output is always f32 at the file's
 * own rate, with the file's channels when it has one or two, else mixed down to two by miniaudio.
 *
 * A decoder reads from the caller's bytes, which must outlive it. It is not thread-safe: the Rust side
 * holds each one behind a lock.
 */

#include "ga_config.h"
#include "miniaudio.h"

#include <stdlib.h>
#include <string.h>

/* Format codes shared with src/decode.rs. */
#define GA_FMT_WAV 1
#define GA_FMT_FLAC 2
#define GA_FMT_MP3 3
#define GA_FMT_VORBIS 4

/* MP3 seek points, computed when an MP3 decoder opens (it scans the frame headers only, which is
   quick); a seek then decodes forward from the nearest point instead of from the start. */
#define GA_MP3_SEEK_POINTS 1024

typedef struct ga_dec {
    ma_decoder decoder; /* must not move after ma_decoder_init_memory, hence the heap */
} ga_dec;

static ma_result ga_dec_init(const void *data, size_t size, int format, ma_uint32 channels, ga_dec *g)
{
    ma_decoder_config config = ma_decoder_config_init(ma_format_f32, channels, 0);
    switch (format) {
        case GA_FMT_WAV: config.encodingFormat = ma_encoding_format_wav; break;
        case GA_FMT_FLAC: config.encodingFormat = ma_encoding_format_flac; break;
        case GA_FMT_MP3:
            config.encodingFormat = ma_encoding_format_mp3;
            config.seekPointCount = GA_MP3_SEEK_POINTS;
            break;
        case GA_FMT_VORBIS: config.encodingFormat = ma_encoding_format_vorbis; break;
        default: return MA_INVALID_ARGS;
    }
    return ma_decoder_init_memory(data, size, &config, &g->decoder);
}

/*
 * Opens a decoder over `size` bytes at `data`. Fills *out_dec, *out_channels (1 or 2: what the decoder
 * outputs), *out_native_channels (the file's own count) and *out_rate. Returns 0, or a miniaudio error
 * code (negative).
 */
GA_API int ga_dec_open(const void *data, size_t size, int format, void **out_dec, unsigned int *out_channels,
                       unsigned int *out_native_channels, unsigned int *out_rate)
{
    ga_dec *g;
    ma_result result;
    ma_format f;
    ma_uint32 channels = 0, rate = 0;

    if (data == NULL || size == 0 || out_dec == NULL || out_channels == NULL || out_native_channels == NULL ||
        out_rate == NULL) {
        return MA_INVALID_ARGS;
    }
    *out_dec = NULL;
    g = (ga_dec *)calloc(1, sizeof(ga_dec));
    if (g == NULL) {
        return MA_OUT_OF_MEMORY;
    }
    result = ga_dec_init(data, size, format, 0, g);
    if (result != MA_SUCCESS) {
        free(g);
        return (int)result;
    }
    result = ma_decoder_get_data_format(&g->decoder, &f, &channels, &rate, NULL, 0);
    if (result != MA_SUCCESS || channels == 0 || rate == 0) {
        ma_decoder_uninit(&g->decoder);
        free(g);
        return result != MA_SUCCESS ? (int)result : (int)MA_INVALID_FILE;
    }
    *out_native_channels = channels;
    if (channels > 2) {
        /* more than two channels: let miniaudio mix them down to stereo */
        ma_decoder_uninit(&g->decoder);
        memset(g, 0, sizeof(*g));
        result = ga_dec_init(data, size, format, 2, g);
        if (result != MA_SUCCESS) {
            free(g);
            return (int)result;
        }
        channels = 2;
    }
    *out_channels = channels;
    *out_rate = rate;
    *out_dec = g;
    return 0;
}

/* The file's length in frames as its decoder reports it (0 when unknown). */
GA_API unsigned long long ga_dec_length(void *dec)
{
    ga_dec *g = (ga_dec *)dec;
    ma_uint64 length = 0;
    if (g == NULL) {
        return 0;
    }
    if (ma_decoder_get_length_in_pcm_frames(&g->decoder, &length) != MA_SUCCESS) {
        return 0;
    }
    return (unsigned long long)length;
}

/*
 * Reads up to `frames` frames of interleaved f32 into `out` (room for frames x channels). Returns the
 * frames read (0 at the end of the file), or a miniaudio error code (negative).
 */
GA_API long long ga_dec_read(void *dec, float *out, unsigned long long frames)
{
    ga_dec *g = (ga_dec *)dec;
    ma_uint64 got = 0;
    ma_result result;
    if (g == NULL || out == NULL) {
        return MA_INVALID_ARGS;
    }
    if (frames == 0) {
        return 0;
    }
    result = ma_decoder_read_pcm_frames(&g->decoder, out, (ma_uint64)frames, &got);
    if (got > 0) {
        return (long long)got;
    }
    if (result == MA_SUCCESS || result == MA_AT_END) {
        return 0;
    }
    return (long long)result;
}

/* Seeks to a frame. Returns 0, or a miniaudio error code (negative). */
GA_API int ga_dec_seek(void *dec, unsigned long long frame)
{
    ga_dec *g = (ga_dec *)dec;
    if (g == NULL) {
        return MA_INVALID_ARGS;
    }
    return (int)ma_decoder_seek_to_pcm_frame(&g->decoder, (ma_uint64)frame);
}

GA_API void ga_dec_close(void *dec)
{
    ga_dec *g = (ga_dec *)dec;
    if (g == NULL) {
        return;
    }
    ma_decoder_uninit(&g->decoder);
    free(g);
}
