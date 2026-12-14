# A 5.1 test piece: 16 bars of Am-F-C-G at 100 bpm, each 4-bar section adds
# one placement — 1-4 pads in front L/R; 5-8 + bass in the LFE and a lead in
# the centre; 9-12 + an arpeggio bouncing between the rear speakers; 13-16 +
# a bell circling FL -> FR -> BR -> BL once a bar. Channel order FL FR FC LFE BL BR.
# Run: uv run --no-project --with numpy python tests/manual/make_5_1_demo.py demo.wav
# then: ffmpeg -i demo.wav -af channelmap=channel_layout=5.1 -sample_fmt s16 demo_5_1.flac
import sys, wave
import numpy as np

SR, BPM = 48000, 100
BEAT = 60 / BPM
BAR = 4 * BEAT
BARS = 16
N = int((BARS * BAR + 3) * SR)  # 3 s of tail
t = np.arange(N) / SR
out = np.zeros((6, N))
FL, FR, FC, LFE, BL, BR = range(6)

def hz(m):
    return 440 * 2 ** ((m - 69) / 12)

def note(ch, start, dur, freq, amp, kind="sine", release=0.3, gains=None):
    i0, n = int(start * SR), int((dur + release) * SR)
    tt = np.arange(n) / SR
    env = np.minimum(1, tt / 0.02) * np.where(tt < dur, 1, np.exp(-(tt - dur) / (release / 4)))
    if kind == "pad":
        w = sum(np.sin(2 * np.pi * freq * (1 + d) * tt) for d in (-0.003, 0, 0.003)) / 3
        env *= np.minimum(1, tt / 0.4)
    elif kind == "bell":
        w = np.sin(2 * np.pi * freq * tt) + 0.4 * np.sin(2 * np.pi * freq * 2.76 * tt)
        env = np.exp(-tt / 0.5) * np.minimum(1, tt / 0.005)
    elif kind == "lead":
        w = np.sin(2 * np.pi * freq * tt) + 0.3 * np.sin(4 * np.pi * freq * tt)
        w *= 1 + 0.15 * np.sin(2 * np.pi * 5 * tt)
    else:
        w = np.sin(2 * np.pi * freq * tt)
    sig = amp * env * w
    sig = sig[: max(0, min(n, N - i0))]
    for c, g in (gains or {ch: 1.0}).items():
        out[c, i0 : i0 + len(sig)] += g * sig

chords = [[57, 60, 64], [53, 57, 60], [48, 52, 55], [55, 59, 62]]  # Am F C G
roots = [45, 41, 36, 43]
lead = [76, 74, 72, 71, 72, 69, 67, 69]  # two notes a bar
for bar in range(BARS):
    s = bar * BAR
    ch = chords[bar % 4]
    root = roots[bar % 4]
    for m in ch:  # pads: lower voicing left, upper right
        note(FL, s, BAR, hz(m), 0.10, "pad")
        note(FR, s, BAR, hz(m + 12), 0.08, "pad")
    if bar >= 4:
        for b in range(4):  # bass pulses on each beat, LFE
            note(LFE, s + b * BEAT, BEAT * 0.6, hz(root - 12), 0.45, release=0.1)
        for k in range(2):  # lead in the centre
            note(FC, s + k * 2 * BEAT, 2 * BEAT * 0.9, hz(lead[(bar * 2 + k) % 8]), 0.18, "lead")
    if bar >= 8:
        arp = ch + [ch[0] + 12]
        for k in range(8):  # eighth notes, alternating rear left/right
            note(BL if k % 2 == 0 else BR, s + k * BEAT / 2, BEAT / 2 * 0.8, hz(arp[k % 4] + 12), 0.10, release=0.15)
    if bar >= 12:
        for k, spk in enumerate((FL, FR, BR, BL)):  # bell circling the room
            note(spk, s + k * BEAT, BEAT, hz(84 + [0, 3, 7, 10][k]), 0.12, "bell")

out /= max(1.0, np.abs(out).max() / 0.89)
pcm = (out.T * 32767).astype("<i2")
with wave.open(sys.argv[1], "wb") as w:
    w.setnchannels(6)
    w.setsampwidth(2)
    w.setframerate(SR)
    w.writeframes(pcm.tobytes())
