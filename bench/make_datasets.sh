#!/usr/bin/env bash
# Builds the three benchmark datasets under $1 (default ./data).
#   silesia : Silesia corpus, 12 mixed files, 211 MB (github.com/zlib-ng/corpora mirror)
#   source  : Go 1.27.5 standard library + toolchain source, ~12k small files, 163 MB
#   backup  : two "weekly backups" of a project (sources + x86-64 binaries), second one with
#             ~3% of files edited, plus already-compressed media (png, gz)
set -euo pipefail
OUT=${1:-data}; CORPORA=${CORPORA:-/home/user/dl/corpora}; GO=${GOROOT_SRC:-/usr/local/go}
rm -rf "$OUT"; mkdir -p "$OUT"
cp -r "$CORPORA/silesia" "$OUT/silesia"
# the git mirror stores dickens and webster with LF; the official corpus uses CRLF (211,938,580 bytes total)
for f in dickens webster; do python3 -I -c "import sys;d=open(sys.argv[1],'rb').read();open(sys.argv[2],'wb').write(d.replace(b'\n',b'\r\n'))" "$CORPORA/silesia/$f" "$OUT/silesia/$f"; done
cp -r "$GO/src" "$OUT/source"
# one 1.06 GB file (Silesia repeated 5 times) and an optional compiler source tree (MoonCompiler), used by memtest.py
mkdir -p "$OUT/silesia_x5"; for i in 1 2 3 4 5; do cat $(ls "$OUT"/silesia/* | LC_ALL=C sort); done > "$OUT/silesia_x5/silesia_x5.bin"
if [ -d "${MOON:-/home/user/dl/MoonCompiler}" ]; then mkdir -p "$OUT/mooncompiler"; cp -r "${MOON:-/home/user/dl/MoonCompiler}"/{rtl,compiler,runtime} "$OUT/mooncompiler/"; fi
B="$OUT/backup"; mkdir -p "$B/week1" "$B/media"
cp -r "$GO/src/cmd" "$B/week1/src"
cp -r "$GO/pkg/tool/linux_amd64" "$B/week1/bin"
cp -r "$B/week1" "$B/week2"
# deterministic edits: every 30th file gets a line appended, every 50th is deleted
i=0; while IFS= read -r f; do
  i=$((i+1))
  if (( i % 50 == 0 )); then rm -f "$f"; elif (( i % 30 == 0 )); then echo "// edited in week2 #$i" >> "$f"; fi
done < <(find "$B/week2" -type f | LC_ALL=C sort)
echo "new notes for week2" > "$B/week2/NOTES.txt"
find / -xdev \( -name '*.png' -o -name '*.jpg' \) -size +20k 2>/dev/null | grep -v "^$OUT" | LC_ALL=C sort | head -40 | while read -r f; do cp "$f" "$B/media/$(echo "$f" | tr / _)"; done
find /usr/share/info /usr/share/doc -name '*.gz' -size +20k 2>/dev/null | LC_ALL=C sort | head -60 | while read -r f; do cp "$f" "$B/media/$(echo "$f" | tr / _)"; done
find "$OUT" -exec touch -h -d '2026-12-01 00:00:00' {} +
for d in silesia silesia_x5 mooncompiler source backup; do echo "$d: $(find "$OUT/$d" -type f | wc -l) files, $(du -sb "$OUT/$d" | cut -f1) bytes"; done
