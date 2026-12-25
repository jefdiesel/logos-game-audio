"""Makes the fuzz seeds: small valid files, one per decoder path, plus a few PCM uploads.

    python3 make_seeds.py <out dir>

Needs ffmpeg (with its mp2 and native vorbis encoders), flac and lame on PATH; a seed whose tool is
missing is skipped. Each file is a short chirp with a little noise, so every codec has real work.
The test files in ../rust-lib/testdata are added too.
"""
import math, os, random, shutil, struct, subprocess, sys

out = sys.argv[1]
here = os.path.dirname(os.path.abspath(__file__))
testdata = os.path.join(here, "..", "rust-lib", "testdata")
tmp = os.path.join(out, "tmp")
os.makedirs(tmp, exist_ok=True)
rnd = random.Random(1)
made, skipped = [], []


def raw(rate, channels, seconds=0.4):
    """Interleaved s16 little-endian: a chirp per channel and some noise."""
    n = int(rate * seconds)
    b = bytearray()
    for i in range(n):
        t = i / rate
        for c in range(channels):
            f = 200 + 150 * c + 2000 * t
            v = 0.45 * math.sin(2 * math.pi * f * t) + 0.02 * (rnd.random() - 0.5)
            b += struct.pack("<h", int(v * 32767))
    path = os.path.join(tmp, f"raw-{rate}-{channels}.s16")
    open(path, "wb").write(b)
    return path


def run(target, name, cmd):
    dst_dir = os.path.join(out, target)
    os.makedirs(dst_dir, exist_ok=True)
    dst = os.path.join(dst_dir, name)
    cmd = [dst if a == "OUT" else a for a in cmd]
    if shutil.which(cmd[0]) is None:
        skipped.append(f"{target}/{name} (no {cmd[0]})")
        return
    r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if r.returncode != 0 or not os.path.exists(dst) or os.path.getsize(dst) == 0:
        skipped.append(f"{target}/{name} ({cmd[0]} failed: {r.stderr.decode(errors='replace')[-200:]!r})")
        if os.path.exists(dst):
            os.remove(dst)
        return
    made.append(f"{target}/{name} {os.path.getsize(dst)} bytes")


def ff(target, name, rate, channels, *args, seconds=0.4):
    src = raw(rate, channels, seconds)
    run(target, name, ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "s16le", "-ar", str(rate),
                       "-ac", str(channels), "-i", src, *args, "OUT"])


# WAV: every sample format dr_wav decodes, more than two channels, RF64 and Wave64
for name, rate, ch, args in [
    ("u8-mono-8k.wav", 8000, 1, ["-c:a", "pcm_u8"]),
    ("s16-stereo-22k.wav", 22050, 2, ["-c:a", "pcm_s16le"]),
    ("s24-stereo-48k.wav", 48000, 2, ["-c:a", "pcm_s24le"]),
    ("s32-mono-44k.wav", 44100, 1, ["-c:a", "pcm_s32le"]),
    ("f32-stereo-48k.wav", 48000, 2, ["-c:a", "pcm_f32le"]),
    ("f64-mono-16k.wav", 16000, 1, ["-c:a", "pcm_f64le"]),
    ("alaw-mono-8k.wav", 8000, 1, ["-c:a", "pcm_alaw"]),
    ("mulaw-mono-8k.wav", 8000, 1, ["-c:a", "pcm_mulaw"]),
    ("msadpcm-stereo-22k.wav", 22050, 2, ["-c:a", "adpcm_ms"]),
    ("imaadpcm-mono-11k.wav", 11025, 1, ["-c:a", "adpcm_ima_wav"]),
    ("s16-6ch-48k.wav", 48000, 6, ["-c:a", "pcm_s16le"]),
    ("s16-rf64-44k.wav", 44100, 2, ["-c:a", "pcm_s16le", "-rf64", "always"]),
    ("s16-w64-32k.w64", 32000, 1, ["-c:a", "pcm_s16le", "-f", "w64"]),
]:
    ff("file_wav", name, rate, ch, *args, seconds=0.15)

# FLAC: mono, 24-bit, 6 channels, tiny blocks, verbatim and LPC, silence (constant subframes) and
# an unknown length (written to a pipe, so STREAMINFO keeps 0 samples)
for name, rate, ch, args in [
    ("mono-8k.flac", 8000, 1, ["-c:a", "flac"]),
    ("stereo-44k-lpc.flac", 44100, 2, ["-c:a", "flac", "-compression_level", "8"]),
    ("stereo-44k-verbatim.flac", 44100, 2, ["-c:a", "flac", "-compression_level", "0"]),
    ("s24-stereo-96k.flac", 96000, 2, ["-c:a", "flac", "-sample_fmt", "s32", "-bits_per_raw_sample", "24"]),
    ("6ch-48k.flac", 48000, 6, ["-c:a", "flac"]),
    ("small-blocks-22k.flac", 22050, 2, ["-c:a", "flac", "-frame_size", "192"]),
]:
    ff("file_flac", name, rate, ch, *args, seconds=0.2)
silence = os.path.join(tmp, "silence.s16")
open(silence, "wb").write(bytes(48000 * 2 * 2))
run("file_flac", "silence-48k.flac", ["flac", "-s", "-f", "--force-raw-format", "--endian=little", "--sign=signed",
                                     "--channels=2", "--bps=16", "--sample-rate=48000", "-o", "OUT", silence])
src = raw(44100, 2, 0.2)
dst_dir = os.path.join(out, "file_flac")
if shutil.which("flac"):
    with open(src, "rb") as fi:
        r = subprocess.run(["flac", "-s", "-c", "--force-raw-format", "--endian=little", "--sign=signed", "--channels=2",
                            "--bps=16", "--sample-rate=44100", "-"], stdin=fi, stdout=subprocess.PIPE)
    if r.returncode == 0 and r.stdout:
        open(os.path.join(dst_dir, "unknown-length-44k.flac"), "wb").write(r.stdout)
        made.append(f"file_flac/unknown-length-44k.flac {len(r.stdout)} bytes")

# MP3: MPEG-1, 2 and 2.5 layer III, VBR with a Xing header, an ID3v2 tag, and layer II
src44, src22, src8 = raw(44100, 2, 0.3), raw(22050, 1, 0.3), raw(8000, 1, 0.5)
def lame(name, src, rate, ch, *args):
    a = ["lame", "--quiet", "-r", "-s", str(rate / 1000), "--signed", "--little-endian", "--bitwidth", "16",
         "-m", "j" if ch == 2 else "m", *args, src, "OUT"]
    run("file_mp3", name, a)
lame("mpeg1-cbr128-44k.mp3", src44, 44100, 2, "-b", "128")
lame("mpeg2-cbr32-22k.mp3", src22, 22050, 1, "-b", "32")
lame("mpeg25-8k.mp3", src8, 8000, 1, "-b", "8")
lame("vbr-xing-44k.mp3", src44, 44100, 2, "-V", "5")
lame("id3v2-44k.mp3", src44, 44100, 2, "-b", "96", "--add-id3v2", "--tt", "seed", "--ta", "fuzz")
ff("file_mp3", "layer2-48k.mp2", 48000, 2, "-c:a", "mp2", "-b:a", "128k", "-f", "mp2", seconds=0.2)

# Vorbis: libvorbis through libsndfile when it is installed (mono, stereo, 5.1), and ffmpeg's own
# encoder (stereo only); the libvorbis test file is added below
def sndfile_vorbis(name, rate, ch, quality):
    import ctypes, ctypes.util
    path = ctypes.util.find_library("sndfile") or "/opt/homebrew/lib/libsndfile.dylib"
    try:
        sf = ctypes.CDLL(path)
    except OSError:
        skipped.append(f"file_vorbis/{name} (no libsndfile)")
        return

    class Info(ctypes.Structure):
        _fields_ = [("frames", ctypes.c_int64), ("samplerate", ctypes.c_int), ("channels", ctypes.c_int),
                    ("format", ctypes.c_int), ("sections", ctypes.c_int), ("seekable", ctypes.c_int)]

    sf.sf_open.restype = ctypes.c_void_p
    sf.sf_open.argtypes = [ctypes.c_char_p, ctypes.c_int, ctypes.POINTER(Info)]
    sf.sf_command.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
    sf.sf_writef_short.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_int64]
    sf.sf_close.argtypes = [ctypes.c_void_p]
    os.makedirs(os.path.join(out, "file_vorbis"), exist_ok=True)
    dst = os.path.join(out, "file_vorbis", name)
    info = Info(0, rate, ch, 0x200000 | 0x0060, 0, 0)  # SF_FORMAT_OGG | SF_FORMAT_VORBIS
    h = sf.sf_open(dst.encode(), 0x20, ctypes.byref(info))  # SFM_WRITE
    if not h:
        skipped.append(f"file_vorbis/{name} (libsndfile refused)")
        return
    q = ctypes.c_double(quality)
    sf.sf_command(h, 0x1300, ctypes.byref(q), ctypes.sizeof(q))  # SFC_SET_VBR_ENCODING_QUALITY
    pcm = open(raw(rate, ch, 0.3), "rb").read()
    buf = ctypes.create_string_buffer(pcm, len(pcm))
    sf.sf_writef_short(h, buf, len(pcm) // (2 * ch))
    sf.sf_close(h)
    made.append(f"file_vorbis/{name} {os.path.getsize(dst)} bytes")

for name, rate, ch, q in [("mono-22k.ogg", 22050, 1, 0.1), ("stereo-48k-q9.ogg", 48000, 2, 0.9),
                          ("6ch-48k.ogg", 48000, 6, 0.1), ("3ch-8k.ogg", 8000, 3, 0.3)]:
    sndfile_vorbis(name, rate, ch, q)
ff("file_vorbis", "ffmpeg-stereo-44k.ogg", 44100, 2, "-strict", "-2", "-c:a", "vorbis", "-q:a", "0", seconds=0.3)

# Tags and chunks: ID3v1 and an APEv2 footer on MP3; LIST, fact, smpl and cue chunks in a WAV; a
# FLAC seek table; 65 KB of FLAC frames of 8-channel silence, with and without a length
lame("id3v1-22k.mp3", src22, 22050, 1, "-b", "32", "--id3v1-only", "--tt", "seed", "--ta", "fuzz")
base = os.path.join(out, "file_mp3", "mpeg2-cbr32-22k.mp3")
if os.path.exists(base):
    item = struct.pack("<II", 4, 0) + b"Title\0" + b"seed"
    size = len(item) + 32
    head = b"APETAGEX" + struct.pack("<IIII", 2000, size, 1, 0xA0000000) + bytes(8)
    foot = b"APETAGEX" + struct.pack("<IIII", 2000, size, 1, 0x80000000) + bytes(8)
    open(os.path.join(out, "file_mp3", "ape-footer-22k.mp3"), "wb").write(open(base, "rb").read() + head + item + foot)
    made.append("file_mp3/ape-footer-22k.mp3")
pcm = open(raw(16000, 1, 0.1), "rb").read()
chunk = lambda cid, body: cid + struct.pack("<I", len(body)) + body + (b"\0" if len(body) % 2 else b"")
fmt = struct.pack("<HHIIHH", 1, 1, 16000, 32000, 2, 16)
info = b"INFO" + chunk(b"INAM", b"seed\0") + chunk(b"IART", b"fuzz\0")
smpl = struct.pack("<IIIIIIIII", 0, 0, 62500, 60, 0, 0, 0, 1, 0) + struct.pack("<IIIIII", 0, 0, 100, 1000, 0, 0)
cue = struct.pack("<I", 1) + struct.pack("<II4sIII", 1, 0, b"data", 0, 0, 100)
body = b"WAVE" + chunk(b"fmt ", fmt) + chunk(b"fact", struct.pack("<I", len(pcm) // 2)) + chunk(b"LIST", info) \
    + chunk(b"smpl", smpl) + chunk(b"cue ", cue) + chunk(b"data", pcm)
os.makedirs(os.path.join(out, "file_wav"), exist_ok=True)
open(os.path.join(out, "file_wav", "chunks-16k.wav"), "wb").write(b"RIFF" + struct.pack("<I", len(body)) + body)
made.append("file_wav/chunks-16k.wav")
src = raw(44100, 2, 0.2)
run("file_flac", "seektable-44k.flac", ["flac", "-s", "-f", "-S", "0.02s", "--force-raw-format", "--endian=little",
                                       "--sign=signed", "--channels=2", "--bps=16", "--sample-rate=44100", "-o", "OUT", src])
silent = os.path.join(here, "..", "rust-lib", "testdata", "flac-silent-8ch-16frames.flac")
if os.path.exists(silent):
    d = open(silent, "rb").read()
    head, frames = bytearray(d[:42]), d[42:]
    n = (65536 - len(head)) // len(frames)
    open(os.path.join(out, "file_flac", "silence-bomb-nolength.flac"), "wb").write(bytes(head) + frames * n)
    total = n * 16 * 65535
    head[8 + 13] = (head[8 + 13] & 0xF0) | (total >> 32)
    head[8 + 14:8 + 18] = struct.pack(">I", total & 0xFFFFFFFF)
    open(os.path.join(out, "file_flac", "silence-bomb-length.flac"), "wb").write(bytes(head) + frames * n)
    made.append("file_flac/silence-bomb-{nolength,length}.flac")

# The module's test files
for name, target in [("tone48k-stereo.flac", "file_flac"), ("tone44k-stereo.mp3", "file_mp3"),
                     ("tone22k-mono.mp3", "file_mp3"), ("tone44k-stereo.ogg", "file_vorbis")]:
    p = os.path.join(testdata, name)
    if os.path.exists(p):
        os.makedirs(os.path.join(out, target), exist_ok=True)
        shutil.copy(p, os.path.join(out, target, "testdata-" + name))
        made.append(f"{target}/testdata-{name}")

# PCM: the 4 head bytes pick rate, channels, format and device rate (see src/lib.rs: pcm)
os.makedirs(os.path.join(out, "pcm"), exist_ok=True)
for i, head in enumerate([(0, 0, 0, 0), (1, 1, 1, 1), (2, 1, 2, 2), (4, 0, 1, 3), (3, 1, 2, 0), (7, 0, 0, 0)]):
    n = rnd.randrange(0, 6000)
    body = bytes(rnd.randrange(256) for _ in range(n))
    open(os.path.join(out, "pcm", f"pcm-{i}"), "wb").write(bytes(head) + body)
    made.append(f"pcm/pcm-{i} {4 + n} bytes")

shutil.rmtree(tmp)
print("\n".join(made))
if skipped:
    print("skipped:\n  " + "\n  ".join(skipped))
