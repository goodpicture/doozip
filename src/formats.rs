//! Extraction of other archive formats: ZIP (incl. AES, Zstandard), 7Z, RAR (via RARLAB's UnRAR),
//! ALZ and EGG (via the unalz/unegg crates), TAR (+gz/xz/zst/bz2) and single compressed files. Names are decoded as UTF-8, or CP949 for old Korean ZIP files, and
//! normalized to NFC so names made on a Mac (decomposed Hangul) come out whole.

use crate::split::Volumes;
use crate::{
    CANCELLED, ExtractOpts, ExtractResult, NEED_PASSWORD, Progress, Resolver, WRONG_PASSWORD, ns_to_time, safe_rel,
};
use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Comp {
    None,
    Gz,
    Xz,
    Zst,
    Bz2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Doz,
    Zip,
    SevenZ,
    Tar(Comp),
    Single(Comp),
    Rar,
    Alz,
    Egg,
}

/// Read + Seek over all parts of a (possibly split) archive.
pub struct VolReader {
    vol: Arc<Volumes>,
    pos: u64,
}
impl VolReader {
    pub fn new(vol: Arc<Volumes>) -> Self {
        VolReader { vol, pos: 0 }
    }
}
impl Read for VolReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (self.vol.len().saturating_sub(self.pos) as usize).min(buf.len()).min(1 << 20);
        if n == 0 {
            return Ok(0);
        }
        self.vol.read_at(&mut buf[..n], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for VolReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.vol.len() as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if p < 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

fn lower_name(path: &Path) -> String {
    let s = path.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    // drop a volume number: x.zip.001 -> x.zip
    match s.rsplit_once('.') {
        Some((b, n)) if n.len() == 3 && n.bytes().all(|c| c.is_ascii_digit()) => b.to_string(),
        _ => s,
    }
}

pub fn detect(path: &Path) -> Result<Kind> {
    // formats that find their own volumes (name.part2.rar, .a00, .vol2.egg) are read from the file given
    if let Ok(mut f) = File::open(path) {
        let mut h = [0u8; 8];
        let n = f.read(&mut h).unwrap_or(0);
        let h = &h[..n];
        if h.starts_with(b"Rar!\x1a\x07") {
            return Ok(Kind::Rar);
        }
        if h.starts_with(b"ALZ\x01") {
            return Ok(Kind::Alz);
        }
        if h.starts_with(b"EGGA") {
            return Ok(Kind::Egg);
        }
    }
    let vol = Volumes::open(path)?;
    let mut head = [0u8; 512];
    let n = (vol.len() as usize).min(512);
    vol.read_at(&mut head[..n], 0)?;
    let h = &head[..n];
    let name = lower_name(path);
    if h.starts_with(crate::MAGIC) || h.starts_with(crate::OLD_MAGIC) {
        return Ok(Kind::Doz);
    }
    if h.starts_with(b"PK\x03\x04") || h.starts_with(b"PK\x05\x06") || h.starts_with(b"PK\x07\x08") {
        return Ok(Kind::Zip);
    }
    if h.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return Ok(Kind::SevenZ);
    }
    if n >= 262 && &h[257..262] == b"ustar" {
        return Ok(Kind::Tar(Comp::None));
    }
    let comp = if h.starts_with(b"\x1f\x8b") {
        Comp::Gz
    } else if h.starts_with(b"\xfd7zXZ\x00") {
        Comp::Xz
    } else if h.starts_with(b"\x28\xb5\x2f\xfd") {
        Comp::Zst
    } else if h.starts_with(b"BZh") {
        Comp::Bz2
    } else {
        bail!("unknown archive format: {}", path.display());
    };
    let tarry = [".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tzst", ".tar.bz2", ".tbz", ".tbz2"];
    if tarry.iter().any(|e| name.ends_with(e)) {
        Ok(Kind::Tar(comp))
    } else {
        Ok(Kind::Single(comp))
    }
}

/// File name without archive extensions: "a.tar.gz" -> "a", "b.doz.001" -> "b".
pub fn archive_stem(path: &Path) -> String {
    let full = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".into());
    let mut s = full.clone();
    if let Some((b, n)) = s.rsplit_once('.') {
        if n.len() == 3 && n.bytes().all(|c| c.is_ascii_digit()) {
            s = b.to_string();
        }
    }
    let lower0 = s.to_lowercase();
    for (marker, ext) in [(".part", ".rar"), (".vol", ".egg")] {
        if let Some(i) = lower0.rfind(marker) {
            let tail = &lower0[i + marker.len()..];
            if tail.len() > ext.len() && tail.ends_with(ext) && tail[..tail.len() - ext.len()].bytes().all(|c| c.is_ascii_digit()) {
                s = format!("{}{}", &s[..i], ext);
            }
        }
    }
    let lower = s.to_lowercase();
    for ext in [
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".tbz", ".doz", ".duz", ".zip",
        ".7z", ".tar", ".gz", ".xz", ".zst", ".bz2", ".rar", ".alz", ".egg",
    ] {
        if lower.ends_with(ext) && lower.len() > ext.len() {
            return s[..s.len() - ext.len()].to_string();
        }
    }
    match s.rsplit_once('.') {
        Some((b, _)) if !b.is_empty() => b.to_string(),
        _ => s,
    }
}

pub fn decode_name(raw: &[u8]) -> String {
    let s = match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::EUC_KR.decode(raw).0.into_owned(), // windows-949 superset
    };
    s.replace('\\', "/").nfc().collect()
}

fn decoder(comp: Comp, r: Box<dyn Read + Send>) -> Result<Box<dyn Read + Send>> {
    Ok(match comp {
        Comp::None => r,
        Comp::Gz => Box::new(flate2::read::MultiGzDecoder::new(r)),
        Comp::Xz => Box::new(xz2::read::XzDecoder::new_multi_decoder(r)),
        Comp::Zst => Box::new(zstd::stream::read::Decoder::new(r)?),
        Comp::Bz2 => Box::new(bzip2::read::MultiBzDecoder::new(r)),
    })
}

/// Counts bytes read from the archive, so progress works for streamed formats.
struct Counting<R> {
    inner: R,
    p: Arc<Progress>,
}
impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.p.cancel.load(Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        let n = self.inner.read(buf)?;
        self.p.done.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
}

/// Copies with cancel checks and (optionally) progress by output bytes.
fn copy_out(r: &mut dyn Read, w: &mut dyn Write, p: &Progress, count: bool) -> Result<u64> {
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        p.check()?;
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        w.write_all(&buf[..n])?;
        total += n as u64;
        if count {
            p.done.fetch_add(n as u64, Relaxed);
        }
    }
    Ok(total)
}

/// Names of all entries (for choosing where "smart" extraction puts them).
pub fn list_names(path: &Path, kind: Kind, password: &Option<String>) -> Result<Vec<String>> {
    match kind {
        Kind::Rar => return rar_list(path, password),
        Kind::Alz => {
            let a = unalz::AlzArchive::open(path).map_err(alz_err)?;
            return Ok(a.entries().iter().map(|e| e.file_name.nfc().collect()).collect());
        }
        Kind::Egg => {
            let a = unegg::EggArchive::open_path(path).map_err(egg_err)?;
            return Ok(a.entries().iter().map(|e| e.file_name.nfc().collect()).collect());
        }
        _ => {}
    }
    let vol = Arc::new(Volumes::open(path)?);
    match kind {
        Kind::Doz | Kind::Rar | Kind::Alz | Kind::Egg => unreachable!(),
        Kind::Zip => {
            let z = zip::ZipArchive::new(VolReader::new(vol)).map_err(zip_err)?;
            Ok(z.file_names_raw().map(decode_name).collect())
        }
        Kind::SevenZ => {
            let pw = password.as_deref().map(sevenz_rust2::Password::from).unwrap_or_else(sevenz_rust2::Password::empty);
            let r = sevenz_rust2::ArchiveReader::new(VolReader::new(vol), pw).map_err(sz_err)?;
            Ok(r.archive().files.iter().map(|f| decode_name(f.name.as_bytes())).collect())
        }
        Kind::Tar(c) => {
            let mut a = tar::Archive::new(decoder(c, Box::new(VolReader::new(vol)))?);
            let mut v = Vec::new();
            for e in a.entries()? {
                let e = e?;
                v.push(decode_name(&e.path_bytes()));
            }
            Ok(v)
        }
        Kind::Single(_) => Ok(vec![archive_stem(path)]),
    }
}

fn zip_err(e: zip::result::ZipError) -> anyhow::Error {
    match e {
        zip::result::ZipError::UnsupportedArchive(m) if m == zip::result::ZipError::PASSWORD_REQUIRED => anyhow!(NEED_PASSWORD),
        zip::result::ZipError::InvalidPassword => anyhow!(WRONG_PASSWORD),
        e => anyhow!(e),
    }
}

fn sz_err(e: sevenz_rust2::Error) -> anyhow::Error {
    match e {
        sevenz_rust2::Error::PasswordRequired => anyhow!(NEED_PASSWORD),
        sevenz_rust2::Error::MaybeBadPassword(_) => anyhow!(WRONG_PASSWORD),
        e => anyhow!("{e}"),
    }
}

/// Creates the destination for one entry, honouring the overwrite policy. None = skipped.
fn open_dst(out: &Path, name: &str, res: &mut Resolver) -> Result<Option<(PathBuf, File)>> {
    let rel = safe_rel(name)?;
    let dst = out.join(rel);
    let Some(dst) = res.resolve(&dst)? else { return Ok(None) };
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::symlink_metadata(&dst).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        fs::remove_file(&dst)?;
    }
    let f = File::create(&dst).with_context(|| format!("cannot create {}", dst.display()))?;
    Ok(Some((dst, f)))
}

fn zip_time(dt: Option<zip::DateTime>) -> Option<std::time::SystemTime> {
    let dt = dt?;
    // ZIP stores local time without a zone; treat it as UTC (off by the zone at most)
    let (y, m, d) = (dt.year() as i64, dt.month() as i64, dt.day() as i64);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + dt.hour() as i64 * 3600 + dt.minute() as i64 * 60 + dt.second() as i64;
    Some(ns_to_time(secs.saturating_mul(1_000_000_000)))
}

pub fn extract(path: &Path, kind: Kind, opts: &ExtractOpts) -> Result<ExtractResult> {
    match kind {
        Kind::Rar => return rar_extract(path, opts),
        Kind::Alz => return alz_extract(path, opts),
        Kind::Egg => return egg_extract(path, opts),
        _ => {}
    }
    let vol = Arc::new(Volumes::open(path)?);
    let p = opts.progress.clone();
    let out = opts.out_dir.clone();
    if opts.write {
        fs::create_dir_all(&out)?;
    }
    let mut res = Resolver::new(opts.conflict, opts.ask);
    let mut r = ExtractResult { files: 0, bytes: 0, skipped: 0, out_dir: out.clone() };
    let pw = opts.password.clone();
    match kind {
        Kind::Doz | Kind::Rar | Kind::Alz | Kind::Egg => unreachable!(),
        Kind::Zip => {
            let mut z = zip::ZipArchive::new(VolReader::new(vol)).map_err(zip_err)?;
            let mut total = 0u64;
            for i in 0..z.len() {
                total += z.by_index_raw(i).map(|f| f.size()).unwrap_or(0);
            }
            p.total.store(total, Relaxed);
            for i in 0..z.len() {
                p.check()?;
                let mut f = match &pw {
                    Some(pw) => z.by_index_decrypt(i, pw.as_bytes()),
                    None => z.by_index(i),
                }
                .map_err(zip_err)?;
                let name = decode_name(f.name_raw());
                *p.current.lock().unwrap() = name.clone();
                if f.is_dir() {
                    if opts.write {
                        fs::create_dir_all(out.join(safe_rel(&name)?))?;
                    }
                    continue;
                }
                if f.is_symlink() {
                    continue; // never create links from ZIP files
                }
                let size = f.size();
                let mtime = zip_time(f.last_modified());
                if !opts.write {
                    copy_out(&mut f, &mut io::sink(), &p, true).map_err(|e| map_read_err(e, pw.is_some()))?;
                    r.files += 1;
                    r.bytes += size;
                    continue;
                }
                match open_dst(&out, &name, &mut res)? {
                    None => {
                        r.skipped += 1;
                        p.done.fetch_add(size, Relaxed);
                    }
                    Some((dst, mut w)) => {
                        let n = copy_out(&mut f, &mut w, &p, true).map_err(|e| map_read_err(e, pw.is_some()))?;
                        if let Some(t) = mtime {
                            let _ = w.set_modified(t);
                        }
                        drop(w);
                        let _ = dst;
                        r.files += 1;
                        r.bytes += n;
                    }
                }
            }
        }
        Kind::SevenZ => {
            let pwd = pw.as_deref().map(sevenz_rust2::Password::from).unwrap_or_else(sevenz_rust2::Password::empty);
            let mut a = sevenz_rust2::ArchiveReader::new(VolReader::new(vol), pwd).map_err(sz_err)?;
            p.total.store(a.archive().files.iter().map(|f| f.size).sum(), Relaxed);
            let mut failure: Option<anyhow::Error> = None;
            let result = a.for_each_entries(|entry, reader| {
                let mut step = || -> Result<()> {
                    p.check()?;
                    let name = decode_name(entry.name.as_bytes());
                    *p.current.lock().unwrap() = name.clone();
                    if entry.is_directory {
                        if opts.write {
                            fs::create_dir_all(out.join(safe_rel(&name)?))?;
                        }
                        return Ok(());
                    }
                    if entry.is_anti_item {
                        return Ok(());
                    }
                    if !opts.write {
                        copy_out(reader, &mut io::sink(), &p, true)?;
                        r.files += 1;
                        r.bytes += entry.size;
                        return Ok(());
                    }
                    match open_dst(&out, &name, &mut res)? {
                        None => {
                            copy_out(reader, &mut io::sink(), &p, true)?; // solid streams must be read through
                            r.skipped += 1;
                        }
                        Some((_, mut w)) => {
                            let n = copy_out(reader, &mut w, &p, true)?;
                            if entry.has_last_modified_date {
                                let _ = w.set_modified(entry.last_modified_date.into());
                            }
                            r.files += 1;
                            r.bytes += n;
                        }
                    }
                    Ok(())
                };
                match step() {
                    Ok(()) => Ok(true),
                    Err(e) => {
                        failure = Some(e);
                        Ok(false)
                    }
                }
            });
            if let Some(e) = failure {
                return Err(e);
            }
            result.map_err(sz_err)?;
        }
        Kind::Tar(c) => {
            p.total.store(vol.len(), Relaxed);
            let counted = Counting { inner: VolReader::new(vol), p: p.clone() };
            let mut a = tar::Archive::new(decoder(c, Box::new(counted))?);
            for e in a.entries()? {
                let mut e = e.map_err(cancel_or)?;
                let name = decode_name(&e.path_bytes());
                *p.current.lock().unwrap() = name.clone();
                let et = e.header().entry_type();
                if et.is_dir() {
                    if opts.write {
                        fs::create_dir_all(out.join(safe_rel(&name)?))?;
                    }
                    continue;
                }
                if !et.is_file() {
                    continue; // links and devices are not extracted from TAR files
                }
                let mtime = e.header().mtime().ok().map(|s| ns_to_time((s as i64).saturating_mul(1_000_000_000)));
                if !opts.write {
                    r.bytes += copy_out(&mut e, &mut io::sink(), &p, false)?;
                    r.files += 1;
                    continue;
                }
                match open_dst(&out, &name, &mut res)? {
                    None => r.skipped += 1,
                    Some((_, mut w)) => {
                        r.bytes += copy_out(&mut e, &mut w, &p, false)?;
                        if let Some(t) = mtime {
                            let _ = w.set_modified(t);
                        }
                        r.files += 1;
                    }
                }
            }
        }
        Kind::Single(c) => {
            p.total.store(vol.len(), Relaxed);
            let counted = Counting { inner: VolReader::new(vol), p: p.clone() };
            let mut d = decoder(c, Box::new(counted))?;
            let name = archive_stem(path);
            if !opts.write {
                r.bytes = copy_out(&mut d, &mut io::sink(), &p, false)?;
                r.files = 1;
            } else {
                match open_dst(&out, &name, &mut res)? {
                    None => r.skipped += 1,
                    Some((_, mut w)) => {
                        r.bytes = copy_out(&mut d, &mut w, &p, false)?;
                        r.files = 1;
                    }
                }
            }
        }
    }
    Ok(r)
}

fn cancel_or(e: io::Error) -> anyhow::Error {
    if e.to_string() == CANCELLED { anyhow!(CANCELLED) } else { e.into() }
}

fn map_read_err(e: anyhow::Error, had_password: bool) -> anyhow::Error {
    if e.to_string() == CANCELLED {
        return e;
    }
    if had_password && e.to_string().to_lowercase().contains("invalid") {
        return anyhow!(WRONG_PASSWORD);
    }
    e
}

// ---------------------------------------------------------------- RAR (UnRAR)

// RAR support uses RARLAB's UnRAR source through the `unrar` crate. As its license asks, the
// following paragraph is reproduced here (full license: THIRD_PARTY_LICENSES.md):
//
//   UnRAR source code may be used in any software to handle
//   RAR archives without limitations free of charge, but cannot be
//   used to develop RAR (WinRAR) compatible archiver and to
//   re-create RAR compression algorithm, which is proprietary.
//   Distribution of modified UnRAR source code in separate form
//   or as a part of other software is permitted, provided that
//   full text of this paragraph, starting from "UnRAR source code"
//   words, is included in license, or in documentation if license
//   is not available, and in source code comments of resulting package.
fn rar_err(e: unrar::error::UnrarError) -> anyhow::Error {
    use unrar::error::Code;
    match e.code {
        Code::MissingPassword => anyhow!(NEED_PASSWORD),
        Code::BadPassword => anyhow!(WRONG_PASSWORD),
        _ => anyhow!("RAR: {e}"),
    }
}

fn rar_name(p: &Path) -> String {
    decode_name(p.to_string_lossy().as_bytes())
}

fn rar_archive<'a>(path: &'a Path, password: &'a Option<String>) -> unrar::Archive<'a> {
    let a = match password {
        Some(pw) => unrar::Archive::with_password(path, pw),
        None => unrar::Archive::new(path),
    };
    // a later volume (name.part3.rar) was given: start from the first one
    if a.is_multipart() { a.as_first_part() } else { a }
}

fn rar_list(path: &Path, password: &Option<String>) -> Result<Vec<String>> {
    let mut v = Vec::new();
    for e in rar_archive(path, password).open_for_listing().map_err(rar_err)? {
        let e = e.map_err(rar_err)?;
        v.push(rar_name(&e.filename));
    }
    Ok(v)
}

fn rar_extract(path: &Path, opts: &ExtractOpts) -> Result<ExtractResult> {
    let p = opts.progress.clone();
    let out = opts.out_dir.clone();
    // totals for the progress bar (headers only; split entries appear once per volume)
    let mut total = 0u64;
    if let Ok(list) = rar_archive(path, &opts.password).open_for_listing() {
        for e in list.flatten() {
            if !e.is_split_before() {
                total += e.unpacked_size;
            }
        }
    }
    p.total.store(total, Relaxed);
    if opts.write {
        fs::create_dir_all(&out)?;
    }
    let mut res = Resolver::new(opts.conflict, opts.ask);
    let mut r = ExtractResult { files: 0, bytes: 0, skipped: 0, out_dir: out.clone() };
    let mut arc = rar_archive(path, &opts.password).open_for_processing().map_err(rar_err)?;
    while let Some(h) = arc.read_header().map_err(rar_err)? {
        p.check()?;
        let e = h.entry();
        let name = rar_name(&e.filename);
        let size = e.unpacked_size;
        *p.current.lock().unwrap() = name.clone();
        if e.is_directory() {
            if opts.write {
                fs::create_dir_all(out.join(safe_rel(&name)?))?;
            }
            arc = h.skip().map_err(rar_err)?;
            continue;
        }
        if !opts.write {
            arc = h.test().map_err(rar_err)?;
            r.files += 1;
            r.bytes += size;
            p.done.fetch_add(size, Relaxed);
            continue;
        }
        let dst = out.join(safe_rel(&name)?);
        match res.resolve(&dst)? {
            None => {
                arc = h.skip().map_err(rar_err)?;
                r.skipped += 1;
            }
            Some(d) => {
                if let Some(parent) = d.parent() {
                    fs::create_dir_all(parent)?;
                }
                if fs::symlink_metadata(&d).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                    fs::remove_file(&d)?;
                }
                arc = h.extract_to(&d).map_err(rar_err)?;
                r.files += 1;
                r.bytes += size;
            }
        }
        p.done.fetch_add(size, Relaxed);
    }
    Ok(r)
}

// ---------------------------------------------------------------- ALZ and EGG (unalz, unegg)

fn alz_err(e: unalz::AlzError) -> anyhow::Error {
    match e {
        unalz::AlzError::PasswordNotSet => anyhow!(NEED_PASSWORD),
        unalz::AlzError::InvalidPassword => anyhow!(WRONG_PASSWORD),
        e => {
            let s = e.to_string();
            if s.contains(CANCELLED) { anyhow!(CANCELLED) } else { anyhow!("ALZ: {s}") }
        }
    }
}

fn egg_err(e: unegg::EggError) -> anyhow::Error {
    match e {
        unegg::EggError::PasswordNotSet => anyhow!(NEED_PASSWORD),
        unegg::EggError::InvalidPassword | unegg::EggError::AuthenticationFailed => anyhow!(WRONG_PASSWORD),
        e => {
            let s = e.to_string();
            if s.contains(CANCELLED) { anyhow!(CANCELLED) } else { anyhow!("EGG: {s}") }
        }
    }
}

/// Writer that counts progress and stops the decoder when the user cancels.
struct ProgressWriter<W> {
    inner: W,
    p: Arc<Progress>,
}
impl<W: Write> Write for ProgressWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.p.cancel.load(Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        let n = self.inner.write(buf)?;
        self.p.done.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn alz_extract(path: &Path, opts: &ExtractOpts) -> Result<ExtractResult> {
    let p = opts.progress.clone();
    let out = opts.out_dir.clone();
    let mut a = unalz::AlzArchive::open(path).map_err(alz_err)?;
    let entries = a.entries().to_vec();
    p.total.store(entries.iter().filter(|e| !e.is_directory()).map(|e| e.uncompressed_size).sum(), Relaxed);
    if opts.write {
        fs::create_dir_all(&out)?;
    }
    let pw = opts.password.as_deref();
    if entries.iter().any(|e| e.is_encrypted()) {
        match pw {
            None => bail!(NEED_PASSWORD),
            Some(x) if !a.verify_password(x).map_err(alz_err)? => bail!(WRONG_PASSWORD),
            _ => {}
        }
    }
    let mut res = Resolver::new(opts.conflict, opts.ask);
    let mut r = ExtractResult { files: 0, bytes: 0, skipped: 0, out_dir: out.clone() };
    for (i, e) in entries.iter().enumerate() {
        p.check()?;
        let name: String = e.file_name.nfc().collect();
        *p.current.lock().unwrap() = name.clone();
        if e.is_directory() {
            if opts.write {
                fs::create_dir_all(out.join(safe_rel(&name)?))?;
            }
            continue;
        }
        if !opts.write {
            a.extract_to(i, &mut ProgressWriter { inner: io::sink(), p: p.clone() }, pw).map_err(alz_err)?;
            r.files += 1;
            r.bytes += e.uncompressed_size;
            continue;
        }
        match open_dst(&out, &name, &mut res)? {
            None => {
                r.skipped += 1;
                p.done.fetch_add(e.uncompressed_size, Relaxed);
            }
            Some((dst, f)) => {
                let mut w = ProgressWriter { inner: io::BufWriter::new(f), p: p.clone() };
                let done = a.extract_to(i, &mut w, pw);
                let f = w.inner.into_inner().map_err(|e| e.into_error())?;
                if let Err(err) = done {
                    drop(f);
                    let _ = fs::remove_file(&dst);
                    return Err(alz_err(err));
                }
                if let Some(t) = e.modified_time() {
                    let _ = f.set_modified(t);
                }
                r.files += 1;
                r.bytes += e.uncompressed_size;
            }
        }
    }
    Ok(r)
}

fn egg_extract(path: &Path, opts: &ExtractOpts) -> Result<ExtractResult> {
    use std::cell::RefCell;
    let p = opts.progress.clone();
    let out = opts.out_dir.clone();
    let mut a = unegg::EggArchive::open_path(path).map_err(egg_err)?;
    let entries = a.entries().to_vec();
    p.total.store(entries.iter().filter(|e| !e.is_directory()).map(|e| e.uncompressed_size).sum(), Relaxed);
    if opts.write {
        fs::create_dir_all(&out)?;
        for e in entries.iter().filter(|e| e.is_directory()) {
            fs::create_dir_all(out.join(safe_rel(&e.file_name.nfc().collect::<String>())?))?;
        }
    }
    let pw = opts.password.as_deref();
    if a.is_encrypted() {
        match pw {
            None => bail!(NEED_PASSWORD),
            Some(x) if !a.verify_password(x).map_err(egg_err)? => bail!(WRONG_PASSWORD),
            _ => {}
        }
    }
    let res = RefCell::new(Resolver::new(opts.conflict, opts.ask));
    let failure: RefCell<Option<anyhow::Error>> = RefCell::new(None);
    let written: RefCell<Vec<(PathBuf, Option<std::time::SystemTime>, u64)>> = RefCell::new(Vec::new());
    let skipped = RefCell::new(0usize);
    let (write, pc, outc) = (opts.write, p.clone(), out.clone());
    // one pass over the archive, so solid archives are decoded only once
    let result = a.extract_with(pw, |e| {
        *pc.current.lock().unwrap() = e.file_name.clone();
        if !write {
            return Ok(Some(Box::new(ProgressWriter { inner: io::sink(), p: pc.clone() }) as Box<dyn Write>));
        }
        let name: String = e.file_name.nfc().collect();
        match open_dst(&outc, &name, &mut res.borrow_mut()) {
            Ok(None) => {
                *skipped.borrow_mut() += 1;
                pc.done.fetch_add(e.uncompressed_size, Relaxed);
                Ok(None)
            }
            Ok(Some((dst, f))) => {
                written.borrow_mut().push((dst, e.modified_time(), e.uncompressed_size));
                Ok(Some(Box::new(ProgressWriter { inner: io::BufWriter::new(f), p: pc.clone() }) as Box<dyn Write>))
            }
            Err(err) => {
                let msg = err.to_string();
                *failure.borrow_mut() = Some(err);
                Err(unegg::EggError::Io(io::Error::other(msg)))
            }
        }
    });
    if let Some(e) = failure.into_inner() {
        return Err(e);
    }
    result.map_err(egg_err)?;
    let mut r = ExtractResult { files: 0, bytes: 0, skipped: skipped.into_inner(), out_dir: out };
    if write {
        for (dst, t, size) in written.into_inner() {
            if let (Some(t), Ok(f)) = (t, fs::OpenOptions::new().write(true).open(&dst)) {
                let _ = f.set_modified(t);
            }
            r.files += 1;
            r.bytes += size;
        }
    } else {
        r.files = entries.iter().filter(|e| !e.is_directory()).count();
        r.bytes = entries.iter().filter(|e| !e.is_directory()).map(|e| e.uncompressed_size).sum();
    }
    Ok(r)
}
