/*
 * ga_ma.c: the one place where miniaudio (../miniaudio) and stb_vorbis (../stb_vorbis) are compiled.
 *
 * This is miniaudio's documented way of adding Ogg Vorbis to its decoder: stb_vorbis's declarations
 * come first, then miniaudio's implementation (which sees them and turns its Vorbis backend on), then
 * stb_vorbis's implementation. ga_device.c and ga_decode.c include only miniaudio's declarations, with
 * the same configuration (ga_config.h).
 */
#include "ga_config.h"

/* No Vorbis comments: miniaudio never reads them, and stb_vorbis reads each one byte by byte up to the
   length the file claims, into an allocation of that length (1.3 GB and seconds of work from a 5 KB
   file). stb_vorbis's own option skips the comment packet instead. */
#define STB_VORBIS_NO_COMMENTS

/* The system headers stb_vorbis uses, included first and outside the hidden region below: a system
   function must not be declared hidden, or an ELF link fails to resolve it from libc. */
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <assert.h>
#include <math.h>
#include <limits.h>
#if defined(__linux__) || defined(__linux)
#include <alloca.h>
#endif

/* stb_vorbis declares its functions plain `extern`: hide them like miniaudio's (MA_API). */
#if defined(__GNUC__) || defined(__clang__)
#pragma GCC visibility push(hidden)
#endif
#define STB_VORBIS_HEADER_ONLY
#include "stb_vorbis.c"
#if defined(__GNUC__) || defined(__clang__)
#pragma GCC visibility pop
#endif

#define MINIAUDIO_IMPLEMENTATION
#include "miniaudio.h"

#if defined(__GNUC__) || defined(__clang__)
#pragma GCC visibility push(hidden)
#endif
#undef STB_VORBIS_HEADER_ONLY
#include "stb_vorbis.c"
#if defined(__GNUC__) || defined(__clang__)
#pragma GCC visibility pop
#endif
