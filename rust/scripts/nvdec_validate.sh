#!/usr/bin/env bash
# NVDEC kontrollü yük testi: PowerPanel'in süreç DEC değerini nvidia-smi pmon ile karşılaştırır.
#
# Kullanım (rust/ dizininden):  scripts/nvdec_validate.sh [süre_sn=40]
# Gerekenler: NVIDIA GPU, ffmpeg (cuda hwaccel), nvidia-smi, python3, release build.
#
# İki kaynağın her satırı okunduğu anda monoton saatle damgalanır ve değerler ZAMANA göre
# eşleştirilir (en yakın pmon değeri, ±0.6 sn). pmon'da eksik saniye kaydırma yapmaz.
# Rapor: süreç satırı eksik kare, soluk kare, eşleşme oranı, mutlak fark (anlık + 5 sn blok).
# Çıkış kodu: 0 = geçti, 1 = satır eksik / eşleşme yok, 2 = test kurulamadı (ffmpeg öldü vb.).
set -euo pipefail

DUR="${1:-40}"
BIN="${BIN:-./target/release/power_panel}"
WORK="$(mktemp -d)"
cleanup() { if [ -n "${FF_PID:-}" ]; then kill "$FF_PID" 2>/dev/null || true; fi; rm -rf "$WORK"; }
trap cleanup EXIT

command -v ffmpeg >/dev/null && command -v nvidia-smi >/dev/null && command -v python3 >/dev/null \
  || { echo "ffmpeg, nvidia-smi ve python3 gerekli" >&2; exit 2; }
[ -x "$BIN" ] || { echo "$BIN yok; önce: cargo build --release" >&2; exit 2; }

echo "=> Test videosu üretiliyor (1080p60 H.264, 20 sn, döngüyle oynatılacak)..."
ffmpeg -hide_banner -loglevel error -f lavfi -i "testsrc2=size=1920x1080:rate=60" \
  -t 20 -c:v libx264 -preset ultrafast -pix_fmt yuv420p "$WORK/in.mp4"

# Sistemde başka ffmpeg süreçleri olabilir; satırı ad ile eşleştirmek için benzersiz ad.
PROBE="$WORK/nvdec_probe"
cp "$(command -v ffmpeg)" "$PROBE"

echo "=> NVDEC ile gerçek zamanlı çözme + ölçüm ($DUR sn)..."
"$PROBE" -hide_banner -loglevel error -re -stream_loop -1 -hwaccel cuda \
  -hwaccel_output_format cuda -i "$WORK/in.mp4" -f null - &
FF_PID=$!
sleep 3   # çözücü ısınsın
kill -0 "$FF_PID" 2>/dev/null || { echo "nvdec_probe başlamadı (NVDEC/cuda yok?)" >&2; exit 2; }

python3 - "$BIN" "$FF_PID" "$DUR" <<'PY'
import re, subprocess, sys, threading, time, os
binp, ff, dur = sys.argv[1], sys.argv[2], float(sys.argv[3])
ansi = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
ours, pm = [], []          # (t, dec|None, stale) ve (t, dec|None)

def parse(t, frame):
    row = next((l for l in frame if "nvdec_probe" in ansi.sub("", l)), None)
    if row is None:
        return (t, None, False)
    # cli_row kenarlığı da soluk çizilir; bayatlık kenarlıktan sonraki içeriğin soluk başlaması.
    stale = row.split("\x1b[0m ", 1)[-1].startswith("\x1b[2m")
    vals = re.split(r"\s+", ansi.sub("", row).strip(" │").strip())[1:]   # GFX DEC ENC [SM%]
    d = vals[1].rstrip("%") if len(vals) >= 2 else ""
    return (t, int(d) if d.isdigit() else None, stale)

def read_ours(p):
    # Kare = başlık satırından ("PowerPanel") bir sonraki başlığa kadar. İlk başlıktan önceki
    # satırlar (üst kenarlık, ekran temizleme) kare değildir; akış bitince son kare de kaydedilir.
    frame, t0 = None, None
    for line in p.stdout:
        if "PowerPanel" in ansi.sub("", line):
            if frame is not None:
                ours.append(parse(t0, frame))
            frame, t0 = [], time.monotonic()
        if frame is not None:
            frame.append(line)
    if frame:
        ours.append(parse(t0, frame))

def read_pmon(p):
    for line in p.stdout:
        f = line.split()
        if f and f[0] != "#" and len(f) > 6 and f[1] == ff:
            pm.append((time.monotonic(), int(f[6]) if f[6].isdigit() else None))

# pmon önce başlatılır: aynı anda açılan ikinci bir NVML istemcisi PowerPanel'in ilk
# ölçüm penceresini boşaltabiliyor (ölçüldü: eşzamanlı 3/4, 2 sn önce 4/4 ilk kare dolu).
pp = subprocess.Popen(["nvidia-smi", "pmon", "-s", "u", "-d", "1"], stdout=subprocess.PIPE,
                      stderr=subprocess.DEVNULL, text=True)
threading.Thread(target=read_pmon, args=(pp,), daemon=True).start()
time.sleep(2)
po = subprocess.Popen([binp, "--cli", "--interval", "1"], stdout=subprocess.PIPE,
                      stderr=subprocess.DEVNULL, text=True, encoding="utf-8", errors="ignore")
threading.Thread(target=read_ours, args=(po,), daemon=True).start()
time.sleep(dur)
alive = os.path.exists(f"/proc/{ff}")
for p in (po, pp):
    p.terminate()
time.sleep(0.3)

if not alive:
    print("HATA: nvdec_probe ölçüm sırasında sonlandı", file=sys.stderr); sys.exit(2)
if not ours:
    print("HATA: PowerPanel hiç kare üretmedi", file=sys.stderr); sys.exit(2)

# Sıra koruyan bire bir eşleştirme (DP): iki kaynak da zamanla ilerler; çiftler çaprazlanmaz.
# Önce en çok çift, eşitlikte en küçük toplam zaman farkı. Her çift ±0.6 sn içinde.
# Damgalar örnekleme anını değil, satırın borudan okunduğu anı ölçer.
# Doğruluk karşılaştırması yalnız taze karelerle yapılır (bayat kare pmon örneğini kapmasın).
fr = [(t, d, st) for t, d, st in ours if d is not None and not st]
pv = [(t, d) for t, d in pm if d is not None]
F, P = len(fr), len(pv)
best = [[(0, 0.0)] * (P + 1) for _ in range(F + 1)]   # (çift sayısı, -toplam fark)
for i in range(1, F + 1):
    for j in range(1, P + 1):
        cand = [best[i - 1][j], best[i][j - 1]]
        dt = abs(fr[i - 1][0] - pv[j - 1][0])
        if dt <= 0.6:
            c, cost = best[i - 1][j - 1]
            cand.append((c + 1, cost - dt))
        best[i][j] = max(cand)
pairs, i, j = [], F, P                                 # geri izleme
while i > 0 and j > 0:
    dt = abs(fr[i - 1][0] - pv[j - 1][0])
    if dt <= 0.6 and best[i][j] == (best[i - 1][j - 1][0] + 1, best[i - 1][j - 1][1] - dt):
        pairs.append((fr[i - 1][0], fr[i - 1][1], pv[j - 1][1], fr[i - 1][2])); i -= 1; j -= 1
    elif best[i][j] == best[i - 1][j]:
        i -= 1
    else:
        j -= 1
pairs.reverse()

n = len(ours)
missing = sum(1 for _, d, _ in ours if d is None)
stale = sum(1 for *_, s in ours if s)
print(f"\n=== Sonuç ({n} kare, nvdec_probe pid {ff}) ===")
print(f"süreç satırı görünmeyen kare : {missing}/{n}")
if missing:
    print("  eksik kare sıraları         :", [i for i, (_, d, _) in enumerate(ours) if d is None])
print(f"soluk (bayat) işaretli kare  : {stale}/{n}")
print(f"zamanla eşleşen taze kare    : {len(pairs)}/{len(fr)} "
      f"(pmon'un değer vermediği saniye: {sum(1 for _, d in pm if d is None)})")
# Ortak ölçüm aralığı: pmon 2 sn önce başlar; ön ölçüm ortalamaya girmez.
t_lo, t_hi = ours[0][0], ours[-1][0]
od = [d for _, d, _ in ours if d is not None]
pd = [d for t, d in pm if d is not None and t_lo - 0.6 <= t <= t_hi + 0.6]
if od and pd:
    print(f"ortak aralık ortalaması      : bizim {sum(od)/len(od):.2f} ({len(od)} kare), "
          f"pmon {sum(pd)/len(pd):.2f} ({len(pd)} örnek)")
fresh = pairs
if fresh:
    diff = [abs(a - b) for _, a, b, _ in fresh]
    print(f"taze eşleşmelerde fark       : ortalama {sum(diff)/len(diff):.2f}, en büyük {max(diff)} puan "
          f"({len(fresh)} çift)")
    t0 = fresh[0][0]; blocks = {}
    for t, a, b, _ in fresh:
        blocks.setdefault(int((t - t0) // 5), []).append((round(t - t0, 1), a, b))
    bd = [(abs(sum(a for _, a, _ in v)/len(v) - sum(b for *_, b in v)/len(v)), k, v)
          for k, v in blocks.items() if len(v) >= 3]
    if bd:
        print(f"5 sn blok farkı (taze)       : ortalama {sum(x[0] for x in bd)/len(bd):.2f}, "
              f"en büyük {max(bd)[0]:.2f} puan")
        w = max(bd)
        print(f"  en kötü blok ({w[1]*5}-{w[1]*5+5} sn) çiftleri (t, bizim, pmon): {w[2]}")
if not pairs:
    print("HATA: hiç taze eşleşme yok — doğruluk ölçülemedi", file=sys.stderr)
sys.exit(1 if missing or not pairs else 0)
PY
