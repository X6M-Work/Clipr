"""Mesure du décalage audio/vidéo d'un clip Clipr (ffmpeg requis).

1. Générer la mire (flash blanc + bip 3517 Hz chaque seconde) :
     python tools/avsync.py --make mire.mp4
2. Lancer Clipr, lire la mire en plein écran avec le SON ACTIVÉ
   (ex. ffplay -fs mire.mp4, ou le lecteur Windows), puis Alt+F10.
3. Analyser le clip :
     python tools/avsync.py Clipr_xxx.mp4
   → décalage audio − vidéo par flash, et médiane (budget : |médiane| < 50 ms).
"""

import math
import re
import struct
import subprocess
import sys

TONE = 3517  # fréquence peu courante, facile à isoler du reste du son système


def make(path):
    subprocess.run([
        "ffmpeg", "-v", "error", "-y",
        "-f", "lavfi", "-i", "color=c=black:s=1280x720:r=60:d=20",
        # Bip découpé à l'échantillon près (aevalsrc), pas par trame audio.
        "-f", "lavfi", "-i", rf"aevalsrc='0.5*sin(2*PI*{TONE}*t)*lt(mod(t\,1)\,0.1)':s=48000:d=20",
        "-vf", r"drawbox=c=white:t=fill:enable='lt(mod(t\,1)\,0.1)'",
        "-c:v", "libx264", "-c:a", "aac", "-shortest", path,
    ], check=True)
    print("mire ecrite :", path)


def flashes(path):
    txt = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", path, "-vf",
         "signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-", "-an", "-f", "null", "-"],
        capture_output=True, text=True).stdout
    ts = [float(x) for x in re.findall(r"pts_time:([0-9.]+)", txt)]
    ys = [float(x) for x in re.findall(r"YAVG=([0-9.]+)", txt)]
    out, prev = [], 999.0
    for t, y in zip(ts, ys):
        if y > 128 >= prev:
            out.append(t)
        prev = y
    return out


def tones(path, n=96):
    pcm = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-vn", "-ac", "1", "-ar", "48000",
                          "-f", "s16le", "-"], capture_output=True).stdout
    s = struct.unpack("<%dh" % (len(pcm) // 2), pcm)
    k = 2 * math.cos(2 * math.pi * TONE / 48000)
    power = []
    for i in range(0, len(s) - n, n):  # Goertzel par fenêtre de 2 ms
        a = b = 0.0
        for v in s[i:i + n]:
            a, b = v + k * a - b, a
        power.append(a * a + b * b - k * a * b)
    if not power:
        return []
    thr = max(power) * 0.1
    out = []
    for i, p in enumerate(power):
        t = i * n / 48000
        if p > thr and (not out or t - out[-1] > 0.5):
            out.append(t)
    return out


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--make":
        return make(sys.argv[2])
    if len(sys.argv) != 2:
        print(__doc__)
        return
    f, a = flashes(sys.argv[1]), tones(sys.argv[1])
    print("flashs (s):", [round(x, 3) for x in f])
    print("bips   (s):", [round(x, 3) for x in a])
    d = sorted((b - min(f, key=lambda x: abs(x - b))) * 1000 for b in a if f)
    d = [x for x in d if abs(x) < 300]
    if not d:
        print("aucune paire flash/bip trouvee (son coupe ?)")
        return
    print("audio - video (ms):", [round(x, 1) for x in d])
    print("mediane : %.1f ms" % d[len(d) // 2])


if __name__ == "__main__":
    main()
