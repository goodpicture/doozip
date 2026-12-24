#!/usr/bin/env bash
# Functional checks for extraction modes, overwrite policies, split volumes and other formats.
# Usage: tests/features.sh path/to/doozip
set -uo pipefail
B=$(realpath "$1"); D=$(cd "$(dirname "$0")" && pwd)/data; W=$(mktemp -d); cd "$W"; FAIL=0
ok() { echo "PASS $1"; }; bad() { echo "FAIL $1"; FAIL=1; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

mkdir -p src/proj/sub; echo hello > src/proj/a.txt; head -c 300000 /dev/urandom > src/proj/sub/r.bin; seq 1 50000 > src/proj/sub/n.txt
mkdir -p multi; echo 1 > multi/one.txt; echo 2 > multi/two.txt

# --- dest modes
$B c proj.doz src/proj -m fast 2>/dev/null
(cd src && $B c ../loose.doz ../multi/one.txt ../multi/two.txt -m fast 2>/dev/null)
mkdir o1 o2 o3 o4
$B x proj.doz -o o1 --dest smart 2>/dev/null;  check "smart, one top folder -> no extra folder" "[ -f o1/proj/a.txt ]"
$B x loose.doz -o o2 --dest smart 2>/dev/null; check "smart, several top items -> folder named after archive" "[ -f o2/loose/one.txt ]"
$B x proj.doz -o o3 --dest folder 2>/dev/null; check "folder mode, same-name top folder not doubled" "[ -f o3/proj/a.txt ] && [ ! -d o3/proj/proj ]"
$B x loose.doz -o o4 --dest folder 2>/dev/null; check "folder mode -> loose/" "[ -f o4/loose/two.txt ]"

# --- overwrite policies
echo changed > o1/proj/a.txt
$B x proj.doz -o o1 --existing skip 2>/dev/null;   check "skip keeps existing file" "grep -q changed o1/proj/a.txt"
$B x proj.doz -o o1 --existing rename 2>/dev/null; check "rename writes a (2).txt" "[ -f 'o1/proj/a (2).txt' ] && grep -q hello 'o1/proj/a (2).txt'"
$B x proj.doz -o o1 --existing overwrite 2>/dev/null; check "overwrite replaces" "grep -q hello o1/proj/a.txt"
printf 'S\n' | $B x proj.doz -o o1 --existing ask 2>/dev/null; check "ask + skip all" "grep -q hello o1/proj/a.txt"

# --- split volumes, with password
head -c 3000000 /dev/urandom > src/big.bin
DOOZIP_PASSWORD=pw $B c sp.doz src/big.bin src/proj -m fast --split 1M 2>/dev/null
check "split makes parts" "[ -f sp.doz.001 ] && [ -f sp.doz.004 ] && [ ! -f sp.doz ]"
DOOZIP_PASSWORD=pw $B t sp.doz.001 2>/dev/null; check "test split archive from .001" "[ \$? -eq 0 ]"
mkdir o5; DOOZIP_PASSWORD=pw $B x sp.doz -o o5 2>/dev/null; check "extract split by base name" "cmp -s o5/big.bin src/big.bin"
out=$($B t sp.doz.001 2>&1); check "missing password is reported" "echo \"\$out\" | grep -q 'password required'"
mv sp.doz.003 sp.hidden; $B t sp.doz.001 -p pw >/dev/null 2>&1; check "missing part is an error" "[ \$? -ne 0 ]"; mv sp.hidden sp.doz.003

# --- other formats
(cd src && zip -qr ../z.zip proj && 7z a -bso0 -bd ../s.7z proj && tar czf ../t.tgz proj && tar cJf ../t.txz proj && tar --zstd -cf ../t.tar.zst proj && gzip -kc proj/sub/n.txt > ../n.txt.gz)
for f in z.zip s.7z t.tgz t.txz t.tar.zst; do rm -rf of; mkdir of; $B x $f -o of --dest smart 2>/dev/null; check "extract $f" "diff -r src/proj of/proj >/dev/null"; done
rm -rf of; mkdir of; $B x n.txt.gz -o of 2>/dev/null; check "extract single .gz" "cmp -s of/n.txt src/proj/sub/n.txt"
(cd src && 7z a -bso0 -bd -tzip -mem=AES256 -ppw ../aes.zip proj && 7z a -bso0 -bd -ppw -mhe=on ../enc.7z proj)
rm -rf of; mkdir of; out=$($B x aes.zip -o of 2>&1); check "AES zip asks for password" "echo \"\$out\" | grep -q 'password required'"
rm -rf of; mkdir of; $B x aes.zip -o of -p pw 2>/dev/null; check "AES zip with password" "diff -r src/proj of/proj >/dev/null"
rm -rf of; mkdir of; $B x aes.zip -o of -p nope >/dev/null 2>&1; check "AES zip wrong password fails" "[ \$? -ne 0 ]"
rm -rf of; mkdir of; $B x enc.7z -o of -p pw 2>/dev/null; check "encrypted 7z with password" "diff -r src/proj of/proj >/dev/null"
rm -rf of; mkdir of; out=$($B x enc.7z -o of 2>&1); check "encrypted 7z asks for password" "echo \"\$out\" | grep -q 'password required'"

# --- Korean names: CP949 zip (old Windows) and NFD (macOS)
# CP949 bytes as stored by old Korean Windows tools (no UTF-8 flag), and NFD as made on macOS
python3 -I - <<'PY'
import struct, zlib, unicodedata
def entry(name_bytes, data, flags):
    crc = zlib.crc32(data)
    local = struct.pack("<IHHHHHIIIHH", 0x04034b50, 20, flags, 0, 0, 0, crc, len(data), len(data), len(name_bytes), 0) + name_bytes + data
    central = struct.pack("<IHHHHHHIIIHHHHHII", 0x02014b50, 20, 20, flags, 0, 0, 0, crc, len(data), len(data), len(name_bytes), 0, 0, 0, 0, 0, 0) + name_bytes
    return local, central
items = [("한글폴더/보고서.txt".encode("cp949"), b"cp949 ok", 0),
         (unicodedata.normalize("NFD", "맥에서/회의록.txt").encode("utf-8"), b"nfd ok", 0x800)]
out = b""; cds = []
for nb, d, fl in items:
    l, c = entry(nb, d, fl)
    cds.append((c, len(out))); out += l
cd = b""
for c, off in cds:
    cd += c[:42] + struct.pack("<I", off) + c[46:]
end = struct.pack("<IHHHHIIH", 0x06054b50, 0, 0, len(items), len(items), len(cd), len(out), 0)
open("cp949.zip", "wb").write(out + cd + end)
PY
rm -rf of; mkdir of; $B x cp949.zip -o of 2>/dev/null
check "CP949 name decoded" "[ -f of/한글폴더/보고서.txt ]"
check "NFD name normalized to NFC" "[ -f of/맥에서/회의록.txt ]"

# --- unsafe paths in zip
python3 -I -c "import zipfile; z=zipfile.ZipFile('evil.zip','w'); z.writestr('../evil.txt','x'); z.close()"
rm -rf of; mkdir of; $B x evil.zip -o of >/dev/null 2>&1; check "zip with ../ is refused" "[ \$? -ne 0 ] && [ ! -f evil.txt ]"


# --- RAR (UnRAR), ALZ and EGG samples from tests/data
x() { rm -rf of; mkdir of; "$B" x "$@" -o of >/dev/null 2>&1; }
x "$D/rar/test_read_format_rar.rar";               check "RAR4 extract" "grep -q 'test text document' of/test.txt"
x "$D/rar/test_read_format_rar5_multiple_files.rar"
check "RAR5 contents match the generator" "python3 -I -c \"
import struct,sys
for m in (1,2,3,4):
    d=open('of/test%d.bin'%m,'rb').read()
    for i in range(len(d)//4):
        k=i+1; v=max(k*k-3*k+1+m,0)
        assert struct.unpack_from('<I',d,i*4)[0]==v&0xffffffff, (m,i)
\""
x "$D/rar/test_read_format_rar5_solid.rar";         check "RAR5 solid" "[ \$(find of -type f | wc -l) -ge 1 ]"
x "$D/rar/test_read_format_rar_compress_best.rar";  check "RAR4 best compression" "[ \$(find of -type f | wc -l) -ge 3 ]"
x "$D/rar/test_read_format_rar5_multiarchive.part03.rar"; check "RAR5 multi-volume from a middle part" "[ \$(du -sb of | cut -f1) -gt 500000 ]"
out=$("$B" x "$D/rar/test_read_format_rar4_solid_encrypted.rar" -o of 2>&1); check "RAR asks for password" "echo \"\$out\" | grep -q 'password required'"
x "$D/rar/test_read_format_rar4_solid_encrypted.rar" -p password; check "RAR4 encrypted with password" "[ \$(find of -type f | wc -l) -eq 4 ]"
x "$D/rar/test_read_format_rar4_solid_encrypted.rar" -p nope; check "RAR wrong password fails" "[ \$? -ne 0 ]"
out=$("$B" l "$D/rar/test_read_format_rar5_encrypted_filenames.rar" 2>&1); check "RAR5 encrypted names need password to list" "echo \"\$out\" | grep -q 'password required'"
x "$D/rar/test_read_format_rar5_encrypted_filenames.rar" -p password; check "RAR5 encrypted names with password" "[ \$(find of -type f | wc -l) -eq 4 ]"
rm -rf of; mkdir of; "$B" x "$D/rar/test_read_format_rar5_multiple_files.rar" -o of --dest smart >/dev/null 2>&1; check "RAR smart dest makes a folder" "[ -d of/test_read_format_rar5_multiple_files ]"
for f in normal.alz bzip2.alz dir_tree.alz split_store.alz; do x "$D/alz/$f"; check "ALZ $f" "[ \$(find of -type f | wc -l) -ge 1 ]"; done
out=$("$B" x "$D/alz/enc_deflate.alz" -o of 2>&1); check "ALZ asks for password" "echo \"\$out\" | grep -q 'password required'"
x "$D/alz/enc_deflate.alz" -p test1234; check "ALZ encrypted with password" "[ \$(find of -type f | wc -l) -ge 1 ]"
x "$D/alz/enc_deflate.alz" -p nope; check "ALZ wrong password fails" "[ \$? -ne 0 ]"
for f in normal.egg azo.egg azo_pe.egg solid.egg lzma5.egg bzip2_big.egg split_store.vol1.egg; do x "$D/egg/$f"; check "EGG $f" "[ \$(find of -type f | wc -l) -ge 1 ]"; done
out=$("$B" x "$D/egg/enc_aes256.egg" -o of 2>&1); check "EGG asks for password" "echo \"\$out\" | grep -q 'password required'"
for f in enc_aes256.egg enc_lea_bzip2.egg enc_zip20.egg; do x "$D/egg/$f" -p test1234; check "EGG $f with password" "[ \$(find of -type f | wc -l) -ge 1 ]"; done
x "$D/egg/enc_aes256.egg" -p nope; check "EGG wrong password fails" "[ \$? -ne 0 ]"
"$B" t "$D/egg/solid.egg" >/dev/null 2>&1; check "EGG test command" "[ \$? -eq 0 ]"
"$B" t "$D/alz/normal.alz" >/dev/null 2>&1; check "ALZ test command" "[ \$? -eq 0 ]"
"$B" t "$D/rar/test_read_format_rar5_solid.rar" >/dev/null 2>&1; check "RAR test command" "[ \$? -eq 0 ]"

cd /; rm -rf "$W"; [ $FAIL -eq 0 ] && echo "ALL PASSED" || { echo "SOME FAILED"; exit 1; }
