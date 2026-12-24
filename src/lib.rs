//! Doozip: a solid, deduplicating, multi-threaded archiver.
//!
//! Archive layout (all integers little-endian):
//!   header  : MAGIC(8) flags(1) [salt(16) if encrypted]
//!   blocks  : independently compressed blocks, any order
//!   index   : zstd-compressed (and optionally encrypted) table of blocks, chunks, entries
//!   footer  : index_off(8) index_len(8) index_raw_len(8) FOOTER_MAGIC(8)
//!
//! Files are cut into content-defined chunks (FastCDC). Identical chunks are stored once.
//! Unique chunks are packed into three streams (general / x86 executables / incompressible),
//! each cut into blocks that are compressed in parallel and can be decompressed in parallel.

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, mpsc};

mod desktop;
mod formats;
mod split;
#[cfg(windows)]
mod gui;

use split::{SplitWriter, Volumes};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"DOOZIP\x00\x01";
const FOOTER_MAGIC: &[u8; 8] = b"DOZEND01";
/// Archives written before the rename to Doozip (.duz) use these and stay readable.
const OLD_MAGIC: &[u8; 8] = b"DUZIP\x00\x01\x00";
const OLD_FOOTER_MAGIC: &[u8; 8] = b"DUZEND01";
const FLAG_ENCRYPTED: u8 = 1;

/// Error texts the GUI reacts to.
pub const CANCELLED: &str = "cancelled";
pub const NEED_PASSWORD: &str = "password required";
pub const WRONG_PASSWORD: &str = "wrong password or corrupted archive";

const KIND_FILE: u8 = 0;
const KIND_DIR: u8 = 1;
const KIND_LINK: u8 = 2;

const CODEC_STORE: u8 = 0;
const CODEC_ZSTD: u8 = 1;
const CODEC_LZMA: u8 = 2;
const FILTER_NONE: u8 = 0;
const FILTER_BCJ_X86: u8 = 1;

const CDC_MIN: usize = 16 * 1024;
const CDC_AVG: usize = 64 * 1024;
const CDC_MAX: usize = 256 * 1024;
/// Files larger than this are streamed instead of read whole into memory.
const BIG_FILE: u64 = 32 << 20;
/// Files per parallel read batch / bytes per batch.
const BATCH_FILES: usize = 512;

// ---------------------------------------------------------------- CLI

#[derive(Parser)]
#[command(name = "doozip", version, about = "Solid, deduplicating, multi-threaded archiver")]
#[command(args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Add Doozip to the Explorer right-click menu for this user (no admin rights needed)
    #[arg(long, conflicts_with = "uninstall")]
    install: bool,
    /// Remove Doozip from the Explorer right-click menu
    #[arg(long)]
    uninstall: bool,
    /// With --install: register doozip.exe where it is instead of copying it to %LOCALAPPDATA%\Programs\Doozip
    #[arg(long, requires = "install")]
    in_place: bool,
    /// Files dropped onto doozip.exe: archives are extracted, anything else is compressed
    #[arg(hide = true)]
    dropped: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an archive
    #[command(alias = "a")]
    C {
        archive: PathBuf,
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Speed/ratio preset
        #[arg(short, long, value_enum, default_value = "normal")]
        mode: Preset,
        /// Override the codec level (zstd 1-22, lzma 0-9)
        #[arg(short, long)]
        level: Option<i32>,
        #[command(flatten)]
        tune: TuneArgs,
        /// Only print the plan (implies -v), do not write an archive
        #[arg(long)]
        dry_run: bool,
        /// Block size in MiB (default: chosen from the mode, input size and memory)
        #[arg(long)]
        block: Option<usize>,
        /// Disable chunk deduplication
        #[arg(long)]
        no_dedup: bool,
        /// Disable the x86 executable filter
        #[arg(long)]
        no_bcj: bool,
        /// Encrypt with a password (or set DOOZIP_PASSWORD)
        #[arg(short, long)]
        password: Option<String>,
        /// Split into parts of this size, e.g. 100M, 700M, 4G (name.doz.001, .002, ...)
        #[arg(long)]
        split: Option<String>,
    },
    /// Extract an archive (.doz, .zip, .7z, .tar, .tgz, .txz, .tzst, .gz, .xz, .zst, .bz2; split parts too)
    X {
        archive: PathBuf,
        /// Base folder (default: the current folder)
        #[arg(short, long, default_value = ".")]
        out: PathBuf,
        /// here: into the base folder; smart: a new folder only if the archive has several top-level
        /// items; folder: always into a folder named after the archive
        #[arg(long, value_enum, default_value = "here")]
        dest: Dest,
        /// What to do with files that already exist
        #[arg(long, value_enum, default_value = "overwrite")]
        existing: Conflict,
        #[command(flatten)]
        tune: TuneArgs,
        #[arg(short, long)]
        password: Option<String>,
    },
    /// Verify every chunk of an archive without writing files
    T {
        archive: PathBuf,
        #[command(flatten)]
        tune: TuneArgs,
        #[arg(short, long)]
        password: Option<String>,
    },
    /// List archive contents
    L {
        archive: PathBuf,
        #[arg(short, long)]
        password: Option<String>,
    },
    /// Same as --install
    #[command(hide = true)]
    Install {
        /// Register this exe where it is instead of copying it to %LOCALAPPDATA%\Programs\Doozip
        #[arg(long)]
        in_place: bool,
    },
    /// Same as --uninstall
    #[command(hide = true)]
    Uninstall,
    /// Settings window (default extract folder and more)
    Settings,
    /// Windows: actions started from the Explorer menu
    #[command(hide = true)]
    Gui { action: String, paths: Vec<PathBuf> },
}

/// Options that control how Doozip fits itself to the machine.
#[derive(clap::Args, Clone, Default)]
pub struct TuneArgs {
    /// Worker threads (default: chosen from CPU cores and memory)
    #[arg(short = 'T', long)]
    pub threads: Option<usize>,
    /// Memory budget in MiB (default: half of available RAM, within any container limit)
    #[arg(long)]
    pub mem: Option<u64>,
    /// Print detected hardware and the chosen settings
    #[arg(short, long)]
    pub verbose: bool,
    /// Pretend to run on other hardware, e.g. "logical=12,physical=6,total=64G,avail=48G"
    #[arg(long, hide = true)]
    pub sim: Option<String>,
}

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq)]
pub enum Preset {
    /// zstd level 3, 8 MiB blocks
    Fast,
    /// zstd level 9 + long window, 32 MiB blocks
    Normal,
    /// LZMA2 preset 9, 64 MiB blocks
    Max,
    /// LZMA2 preset 9 extreme, 128 MiB blocks
    Ultra,
}

#[derive(Clone, Copy)]
struct Cfg {
    codec: u8,
    level: i32,
    block: usize,
    /// largest LZMA2 dictionary; the real one is min(this, block length)
    dict: usize,
    bcj: bool,
}

fn preset_cfg(p: Preset) -> Cfg {
    match p {
        Preset::Fast => Cfg { codec: CODEC_ZSTD, level: 3, block: 8 << 20, dict: 0, bcj: true },
        Preset::Normal => Cfg { codec: CODEC_ZSTD, level: 9, block: 32 << 20, dict: 0, bcj: true },
        Preset::Max => Cfg { codec: CODEC_LZMA, level: 9, block: 64 << 20, dict: 64 << 20, bcj: true },
        Preset::Ultra => Cfg { codec: CODEC_LZMA, level: 9 | (1 << 31), block: 128 << 20, dict: 128 << 20, bcj: true },
    }
}

// ---------------------------------------------------------------- varint I/O

#[derive(Default)]
struct W(Vec<u8>);
impl W {
    fn u(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn i(&mut self, v: i64) {
        self.u(((v << 1) ^ (v >> 63)) as u64)
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u(b.len() as u64);
        self.0.extend_from_slice(b);
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> R<'a> {
    fn u(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut s = 0;
        loop {
            let c = *self.b.get(self.p).ok_or_else(|| anyhow!("index truncated"))?;
            self.p += 1;
            if s >= 64 {
                bail!("bad varint");
            }
            v |= ((c & 0x7f) as u64) << s;
            if c < 0x80 {
                return Ok(v);
            }
            s += 7;
        }
    }
    fn i(&mut self) -> Result<i64> {
        let v = self.u()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    fn raw(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p.checked_add(n).ok_or_else(|| anyhow!("bad length"))?;
        let s = self.b.get(self.p..end).ok_or_else(|| anyhow!("index truncated"))?;
        self.p = end;
        Ok(s)
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u()? as usize;
        self.raw(n)
    }
}

// ---------------------------------------------------------------- index model

#[derive(Clone, Default)]
struct BlockRec {
    offset: u64,
    csize: u64,
    rsize: u64,
    codec: u8,
    filter: u8,
}

#[derive(Clone)]
struct ChunkRec {
    block: u32,
    len: u32,
    h: u32,
    off: u32, // derived, not stored
}

#[derive(Clone)]
struct Entry {
    path: String,
    kind: u8,
    mode: u32,
    mtime_ns: i64,
    size: u64,
    link: String,
    refs: Vec<u32>,
}

struct Index {
    blocks: Vec<BlockRec>,
    chunks: Vec<ChunkRec>,
    entries: Vec<Entry>,
}

fn encode_index(ix: &Index) -> Vec<u8> {
    let mut w = W::default();
    w.u(1); // index version
    w.u(ix.blocks.len() as u64);
    for b in &ix.blocks {
        w.u(b.offset);
        w.u(b.csize);
        w.u(b.rsize);
        w.u(b.codec as u64);
        w.u(b.filter as u64);
    }
    // chunks, column-wise; offsets are implied (chunks of a block are contiguous in id order)
    w.u(ix.chunks.len() as u64);
    let mut prev = 0i64;
    for c in &ix.chunks {
        w.i(c.block as i64 - prev);
        prev = c.block as i64;
    }
    for c in &ix.chunks {
        w.u(c.len as u64);
    }
    for c in &ix.chunks {
        w.0.extend_from_slice(&c.h.to_le_bytes());
    }
    // entries, column-wise
    w.u(ix.entries.len() as u64);
    let mut last: &[u8] = b"";
    for e in &ix.entries {
        let p = e.path.as_bytes();
        let common = last.iter().zip(p).take_while(|(a, b)| a == b).count();
        w.u(common as u64);
        w.bytes(&p[common..]);
        last = p;
    }
    for e in &ix.entries {
        w.u(e.kind as u64);
    }
    for e in &ix.entries {
        w.u(e.mode as u64);
    }
    let mut pt = 0i64;
    for e in &ix.entries {
        w.i(e.mtime_ns.wrapping_sub(pt));
        pt = e.mtime_ns;
    }
    for e in &ix.entries {
        w.u(e.size);
    }
    for e in &ix.entries {
        if e.kind == KIND_LINK {
            w.bytes(e.link.as_bytes());
        }
    }
    for e in &ix.entries {
        if e.kind == KIND_FILE {
            w.u(e.refs.len() as u64);
        }
    }
    let mut pr = -1i64;
    for e in &ix.entries {
        for &r in &e.refs {
            w.i(r as i64 - (pr + 1));
            pr = r as i64;
        }
    }
    w.0
}

fn decode_index(b: &[u8]) -> Result<Index> {
    let mut r = R { b, p: 0 };
    if r.u()? != 1 {
        bail!("unsupported index version");
    }
    let nb = r.u()? as usize;
    let mut blocks = Vec::with_capacity(nb.min(1 << 20));
    for _ in 0..nb {
        blocks.push(BlockRec {
            offset: r.u()?,
            csize: r.u()?,
            rsize: r.u()?,
            codec: r.u()? as u8,
            filter: r.u()? as u8,
        });
    }
    let nc = r.u()? as usize;
    let mut chunks: Vec<ChunkRec> = Vec::with_capacity(nc.min(1 << 24));
    let mut prev = 0i64;
    for _ in 0..nc {
        prev += r.i()?;
        if prev < 0 || prev as usize >= nb {
            bail!("chunk refers to missing block");
        }
        chunks.push(ChunkRec { block: prev as u32, len: 0, h: 0, off: 0 });
    }
    let mut ends = vec![0u64; nb];
    for c in chunks.iter_mut() {
        c.len = u32::try_from(r.u()?)?;
        let e = &mut ends[c.block as usize];
        c.off = u32::try_from(*e)?;
        *e += c.len as u64;
    }
    for c in chunks.iter_mut() {
        c.h = u32::from_le_bytes(r.raw(4)?.try_into()?);
    }
    for (i, b) in blocks.iter().enumerate() {
        if ends[i] != b.rsize {
            bail!("block {i} size mismatch in index");
        }
    }
    let ne = r.u()? as usize;
    let mut entries: Vec<Entry> = Vec::with_capacity(ne.min(1 << 24));
    let mut last: Vec<u8> = Vec::new();
    for _ in 0..ne {
        let common = r.u()? as usize;
        let suffix = r.bytes()?;
        if common > last.len() {
            bail!("bad path prefix");
        }
        let mut p = last[..common].to_vec();
        p.extend_from_slice(suffix);
        entries.push(Entry {
            path: String::from_utf8(p.clone())?,
            kind: 0,
            mode: 0,
            mtime_ns: 0,
            size: 0,
            link: String::new(),
            refs: Vec::new(),
        });
        last = p;
    }
    for e in entries.iter_mut() {
        e.kind = r.u()? as u8;
    }
    for e in entries.iter_mut() {
        e.mode = r.u()? as u32;
    }
    let mut pt = 0i64;
    for e in entries.iter_mut() {
        pt = pt.wrapping_add(r.i()?);
        e.mtime_ns = pt;
    }
    for e in entries.iter_mut() {
        e.size = r.u()?;
    }
    for e in entries.iter_mut() {
        if e.kind == KIND_LINK {
            e.link = String::from_utf8(r.bytes()?.to_vec())?;
        }
    }
    let mut counts = Vec::with_capacity(ne);
    for e in entries.iter() {
        counts.push(if e.kind == KIND_FILE { r.u()? as usize } else { 0 });
    }
    let mut pr = -1i64;
    for (e, &n) in entries.iter_mut().zip(&counts) {
        let mut total = 0u64;
        for _ in 0..n {
            pr = pr + 1 + r.i()?;
            if pr < 0 || pr as usize >= nc {
                bail!("entry refers to missing chunk");
            }
            total += chunks[pr as usize].len as u64;
            e.refs.push(pr as u32);
        }
        if e.kind == KIND_FILE && total != e.size {
            bail!("size mismatch for {}", e.path);
        }
    }
    Ok(Index { blocks, chunks, entries })
}

// ---------------------------------------------------------------- crypto

struct Crypto {
    cipher: chacha20poly1305::XChaCha20Poly1305,
}

impl Crypto {
    fn new(password: &str, salt: &[u8; 16]) -> Result<Self> {
        use chacha20poly1305::KeyInit;
        let mut key = [0u8; 32];
        argon2::Argon2::default()
            .hash_password_into(password.as_bytes(), salt, &mut key)
            .map_err(|e| anyhow!("key derivation failed: {e}"))?;
        let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| anyhow!("bad key"))?;
        Ok(Crypto { cipher })
    }
    fn seal(&self, aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        use chacha20poly1305::aead::{Aead, Payload};
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).map_err(|e| anyhow!("rng: {e}"))?;
        let ct = self
            .cipher
            .encrypt(&chacha20poly1305::XNonce::try_from(&nonce[..]).unwrap(), Payload { msg: data, aad })
            .map_err(|_| anyhow!("encryption failed"))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Ok(out)
    }
    fn open(&self, aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        use chacha20poly1305::aead::{Aead, Payload};
        if data.len() < 24 {
            bail!("encrypted data truncated");
        }
        self.cipher
            .decrypt(&chacha20poly1305::XNonce::try_from(&data[..24]).unwrap(), Payload { msg: &data[24..], aad })
            .map_err(|_| anyhow!(WRONG_PASSWORD))
    }
}

fn block_aad(id: u32) -> [u8; 8] {
    let mut a = *b"blk\0\0\0\0\0";
    a[4..8].copy_from_slice(&id.to_le_bytes());
    a
}

fn password_from(arg: &Option<String>) -> Option<String> {
    arg.clone().or_else(|| std::env::var("DOOZIP_PASSWORD").or_else(|_| std::env::var("DUZIP_PASSWORD")).ok()).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------- filters & codecs

/// Reversible x86 branch-target transform (same idea as the BCJ filter in 7-Zip/xz):
/// relative CALL/JMP targets become absolute, so repeated calls to one function look alike.
fn bcj_x86(buf: &mut [u8], encode: bool) {
    let mut i = 0usize;
    while i + 5 <= buf.len() {
        let b = buf[i];
        if b == 0xE8 || b == 0xE9 {
            // Values whose top byte is 0x00/0xFF map onto the same set and every other value is
            // left alone, so the mapping is a bijection. Skipping the 4 operand bytes whether or
            // not they were converted keeps encoder and decoder scanning identical positions.
            if buf[i + 4] == 0x00 || buf[i + 4] == 0xFF {
                let v = i32::from_le_bytes(buf[i + 1..i + 5].try_into().unwrap());
                let pos = (i + 5) as i32;
                let d = if encode { v.wrapping_add(pos) } else { v.wrapping_sub(pos) };
                let d = (d << 7) >> 7; // keep 25-bit signed, so the top byte stays 0x00/0xFF
                buf[i + 1..i + 5].copy_from_slice(&d.to_le_bytes());
            }
            i += 5;
        } else {
            i += 1;
        }
    }
}

fn ceil_log2(n: usize) -> u32 {
    usize::BITS - n.saturating_sub(1).leading_zeros()
}

fn compress_block(cfg: &Cfg, mut data: Vec<u8>, store: bool, exe: bool) -> Result<(Vec<u8>, u8, u8)> {
    if store || data.is_empty() {
        return Ok((data, CODEC_STORE, FILTER_NONE));
    }
    let filter = if exe && cfg.bcj { FILTER_BCJ_X86 } else { FILTER_NONE };
    if filter == FILTER_BCJ_X86 {
        bcj_x86(&mut data, true);
    }
    let out = match cfg.codec {
        CODEC_ZSTD => {
            use zstd::zstd_safe::CParameter;
            let mut c = zstd::bulk::Compressor::new(cfg.level)?;
            let wlog = ceil_log2(data.len()).clamp(17, 27);
            c.set_parameter(CParameter::WindowLog(wlog))?;
            if cfg.level >= 6 {
                c.set_parameter(CParameter::EnableLongDistanceMatching(true))?;
            }
            c.set_parameter(CParameter::ChecksumFlag(true))?;
            c.compress(&data)?
        }
        CODEC_LZMA => {
            let mut opts = xz2::stream::LzmaOptions::new_preset(cfg.level as u32)?;
            // a dictionary larger than the block only costs memory
            let dict = data.len().div_ceil(1 << 20).max(1) << 20;
            opts.dict_size(dict.min(cfg.dict.max(1 << 20)) as u32);
            let mut filters = xz2::stream::Filters::new();
            filters.lzma2(&opts);
            let stream = xz2::stream::Stream::new_stream_encoder(&filters, xz2::stream::Check::Crc32)?;
            let mut enc = xz2::write::XzEncoder::new_stream(Vec::with_capacity(data.len() / 3), stream);
            enc.write_all(&data)?;
            enc.finish()?
        }
        _ => unreachable!(),
    };
    if out.len() >= data.len() {
        if filter == FILTER_BCJ_X86 {
            bcj_x86(&mut data, false);
        }
        return Ok((data, CODEC_STORE, FILTER_NONE));
    }
    Ok((out, cfg.codec, filter))
}

fn decompress_block(b: &BlockRec, data: Vec<u8>) -> Result<Vec<u8>> {
    let mut out = match b.codec {
        CODEC_STORE => data,
        CODEC_ZSTD => {
            use zstd::zstd_safe::DParameter;
            let mut d = zstd::bulk::Decompressor::new()?;
            d.set_parameter(DParameter::WindowLogMax(30))?;
            d.decompress(&data, b.rsize as usize)?
        }
        CODEC_LZMA => {
            let mut out = Vec::with_capacity(b.rsize as usize);
            xz2::read::XzDecoder::new(&data[..]).read_to_end(&mut out)?;
            out
        }
        c => bail!("unknown codec {c}"),
    };
    if out.len() as u64 != b.rsize {
        bail!("block decompressed to wrong size");
    }
    if b.filter == FILTER_BCJ_X86 {
        bcj_x86(&mut out, false);
    }
    Ok(out)
}

// ---------------------------------------------------------------- classification

#[derive(Clone, Copy, PartialEq)]
enum Stream {
    General = 0,
    Exe = 1,
    Store = 2,
}

const COMPRESSED_EXT: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "avif", "heic", "heif", "jxl", "mp3", "aac", "m4a", "ogg", "opus", "flac",
    "mp4", "m4v", "mkv", "webm", "mov", "avi", "wmv", "zip", "7z", "rar", "gz", "tgz", "bz2", "xz", "txz", "zst",
    "lz4", "br", "cab", "jar", "apk", "whl", "nupkg", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "crate",
    "doz", "duz", "egg", "alz", "msi",
];

fn classify(path: &Path, head: &[u8], size: u64) -> Stream {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if COMPRESSED_EXT.contains(&ext.as_str()) {
        return Stream::Store;
    }
    let magic: &[&[u8]] = &[
        b"\x1f\x8b", b"PK\x03\x04", b"7z\xbc\xaf\x27\x1c", b"\xfd7zXZ\x00", b"\x28\xb5\x2f\xfd", b"\x89PNG",
        b"\xff\xd8\xff", b"Rar!", b"BZh", b"OggS", b"fLaC", b"GIF8",
    ];
    if magic.iter().any(|m| head.starts_with(m)) {
        return Stream::Store;
    }
    if head.len() >= 20 && head.starts_with(b"\x7fELF") && matches!(head[18], 0x03 | 0x3E) {
        return Stream::Exe;
    }
    if head.len() >= 64 && head.starts_with(b"MZ") {
        return Stream::Exe;
    }
    if size >= 128 * 1024 && head.len() >= 32 * 1024 {
        let sample = &head[..head.len().min(64 * 1024)];
        if let Ok(c) = zstd::bulk::compress(sample, 1) {
            if c.len() * 100 > sample.len() * 97 {
                return Stream::Store;
            }
        }
    }
    Stream::General
}

// ---------------------------------------------------------------- job state shared with the GUI

/// Progress and cancellation for one job, read by the progress window.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
}
impl Progress {
    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Relaxed) {
            bail!(CANCELLED);
        }
        Ok(())
    }
}

/// What to do when a file being extracted already exists.
#[derive(Clone, Copy, PartialEq, Debug, ValueEnum)]
pub enum Conflict {
    Overwrite,
    Skip,
    Rename,
    Ask,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Decision {
    Overwrite,
    Skip,
    Rename,
    OverwriteAll,
    SkipAll,
    RenameAll,
    Cancel,
}

pub type AskFn<'a> = &'a (dyn Fn(&Path) -> Decision + Sync);

pub struct Resolver<'a> {
    policy: Conflict,
    ask: Option<AskFn<'a>>,
}
impl<'a> Resolver<'a> {
    pub fn new(policy: Conflict, ask: Option<AskFn<'a>>) -> Self {
        Resolver { policy, ask }
    }
    /// Where to write `dst`, or None to skip it.
    pub fn resolve(&mut self, dst: &Path) -> Result<Option<PathBuf>> {
        let Ok(meta) = fs::symlink_metadata(dst) else { return Ok(Some(dst.to_path_buf())) };
        if meta.is_dir() {
            bail!("a folder is in the way: {}", dst.display());
        }
        let d = match self.policy {
            Conflict::Overwrite => Decision::Overwrite,
            Conflict::Skip => Decision::Skip,
            Conflict::Rename => Decision::Rename,
            Conflict::Ask => self.ask.map(|f| f(dst)).unwrap_or(Decision::Overwrite),
        };
        Ok(match d {
            Decision::Overwrite => Some(dst.to_path_buf()),
            Decision::OverwriteAll => {
                self.policy = Conflict::Overwrite;
                Some(dst.to_path_buf())
            }
            Decision::Skip => None,
            Decision::SkipAll => {
                self.policy = Conflict::Skip;
                None
            }
            Decision::Rename => Some(free_name(dst)),
            Decision::RenameAll => {
                self.policy = Conflict::Rename;
                Some(free_name(dst))
            }
            Decision::Cancel => bail!(CANCELLED),
        })
    }
}

/// "report.txt" -> "report (2).txt", the first name not taken.
pub fn free_name(p: &Path) -> PathBuf {
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 2.. {
        let c = p.with_file_name(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&c).is_err() {
            return c;
        }
    }
    unreachable!()
}

/// Where extracted files go, relative to a base folder.
#[derive(Clone, Copy, PartialEq, Debug, ValueEnum)]
pub enum Dest {
    /// straight into the base folder
    Here,
    /// into the base folder if the archive holds one top-level item, else into a new folder
    Smart,
    /// into a new folder named after the archive (not doubled if the archive already has it)
    Folder,
}

/// The single top-level name, if every entry lives under it (or it is the only entry).
pub fn single_top(names: &[String]) -> Option<String> {
    let mut top: Option<&str> = None;
    for n in names {
        let n = n.trim_start_matches("./").trim_start_matches('/');
        let t = n.split('/').next().unwrap_or("");
        if t.is_empty() {
            continue;
        }
        match top {
            None => top = Some(t),
            Some(x) if x == t => {}
            _ => return None,
        }
    }
    top.map(str::to_string)
}

pub fn target_dir(archive: &Path, base: &Path, mode: Dest, names: &[String]) -> PathBuf {
    let stem = formats::archive_stem(archive);
    match mode {
        Dest::Here => base.to_path_buf(),
        Dest::Smart => {
            if single_top(names).is_some() {
                base.to_path_buf()
            } else {
                base.join(stem)
            }
        }
        Dest::Folder => {
            if single_top(names).as_deref() == Some(stem.as_str()) {
                base.to_path_buf()
            } else {
                base.join(stem)
            }
        }
    }
}

pub struct ExtractOpts<'a> {
    pub out_dir: PathBuf,
    pub tune: TuneArgs,
    pub password: Option<String>,
    pub write: bool,
    pub conflict: Conflict,
    pub ask: Option<AskFn<'a>>,
    pub progress: Arc<Progress>,
    pub quiet: bool,
}

#[derive(Debug)]
pub struct ExtractResult {
    pub files: usize,
    pub bytes: u64,
    pub skipped: usize,
    pub out_dir: PathBuf,
}

/// Entry names of any supported archive.
pub fn archive_names(archive: &Path, password: &Option<String>) -> Result<Vec<String>> {
    match formats::detect(archive)? {
        formats::Kind::Doz => Ok(open_archive(archive, password.clone())?.ix.entries.into_iter().map(|e| e.path).collect()),
        k => formats::list_names(archive, k, password),
    }
}

/// Extract or test any supported archive.
pub fn extract_any(archive: &Path, opts: &ExtractOpts) -> Result<ExtractResult> {
    let t0 = Instant::now();
    let r = match formats::detect(archive)? {
        formats::Kind::Doz => extract_doz(archive, opts)?,
        k => formats::extract(archive, k, opts)?,
    };
    if !opts.quiet {
        let el = t0.elapsed().as_secs_f64();
        eprintln!(
            "{} {} files, {}{}, {:.2}s ({:.0} MB/s){}",
            if opts.write { "extracted" } else { "verified" },
            r.files,
            human(r.bytes),
            if r.skipped > 0 { format!(", skipped {} existing", r.skipped) } else { String::new() },
            el,
            r.bytes as f64 / 1e6 / el.max(1e-9),
            if opts.write { format!(" -> {}", r.out_dir.display()) } else { ": all OK".into() }
        );
    }
    Ok(r)
}

// ---------------------------------------------------------------- hardware & auto-tuning

#[derive(Clone, Debug)]
struct Hw {
    logical: usize,
    physical: usize,
    total_mem: u64,
    avail_mem: u64,
    note: String,
}

fn parse_bytes(v: &str) -> Option<u64> {
    let v = v.trim();
    let (num, mul) = match v.chars().last()? {
        'G' | 'g' => (&v[..v.len() - 1], 1u64 << 30),
        'M' | 'm' => (&v[..v.len() - 1], 1 << 20),
        'K' | 'k' => (&v[..v.len() - 1], 1 << 10),
        _ => (v, 1 << 20), // bare numbers are MiB
    };
    num.parse::<f64>().ok().map(|n| (n * mul as f64) as u64)
}

fn detect_hw(sim: &Option<String>) -> Result<Hw> {
    if let Some(spec) = sim {
        let mut hw = Hw { logical: 4, physical: 4, total_mem: 8 << 30, avail_mem: 6 << 30, note: "simulated".into() };
        for kv in spec.split(',') {
            let (k, v) = kv.split_once('=').ok_or_else(|| anyhow!("bad --sim item {kv}"))?;
            let bad = || anyhow!("bad --sim value {kv}");
            match k.trim() {
                "logical" => hw.logical = v.parse().map_err(|_| bad())?,
                "physical" => hw.physical = v.parse().map_err(|_| bad())?,
                "total" => hw.total_mem = parse_bytes(v).ok_or_else(bad)?,
                "avail" => hw.avail_mem = parse_bytes(v).ok_or_else(bad)?,
                _ => bail!("unknown --sim key {k}"),
            }
        }
        hw.physical = hw.physical.clamp(1, hw.logical.max(1));
        return Ok(hw);
    }
    // available_parallelism honours CPU affinity (taskset) and container CPU quotas
    let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let machine_logical = num_logical_on_machine().max(logical);
    let machine_physical = sysinfo::System::physical_core_count().unwrap_or(machine_logical).max(1);
    // scale physical cores to the share of logical CPUs we may use
    let physical = ((machine_physical * logical).div_ceil(machine_logical)).clamp(1, logical);
    let mut sys = sysinfo::System::new().map_err(|e| anyhow!("system info: {e:?}"))?;
    sys.refresh_memory();
    let (mut total, mut avail) = (sys.total_memory(), sys.available_memory());
    let mut note = String::from("system");
    if let Some((limit, used)) = cgroup_memory() {
        if limit < total {
            total = limit;
            avail = avail.min(limit.saturating_sub(used));
            note = "container memory limit".into();
        }
    }
    if total == 0 {
        total = 4 << 30;
        avail = 2 << 30;
        note = "memory unknown, assuming 4 GiB".into();
    }
    Ok(Hw { logical, physical, total_mem: total, avail_mem: avail.min(total), note })
}

/// Memory limit and usage of this process's cgroup (v1 or v2), taking the tightest limit up the tree.
#[cfg(target_os = "linux")]
fn cgroup_memory() -> Option<(u64, u64)> {
    let read = |p: &Path| fs::read_to_string(p).ok().and_then(|v| v.trim().parse::<u64>().ok());
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let mut best: Option<(u64, u64)> = None;
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (_, ctrl, path) = (parts.next()?, parts.next()?, parts.next()?);
        let (root, limit_file, usage_file) = if ctrl.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory", "memory.limit_in_bytes", "memory.usage_in_bytes")
        } else if ctrl.is_empty() {
            ("/sys/fs/cgroup", "memory.max", "memory.current")
        } else {
            continue;
        };
        let mut dir = PathBuf::from(root).join(path.trim_start_matches('/'));
        loop {
            if let Some(limit) = read(&dir.join(limit_file)) {
                if limit < (1u64 << 60) && best.is_none_or(|(l, _)| limit < l) {
                    // file cache counts as usage but is reclaimed under pressure
                    let inactive = fs::read_to_string(dir.join("memory.stat"))
                        .ok()
                        .and_then(|st| {
                            st.lines().find_map(|l| {
                                let (k, v) = l.split_once(' ')?;
                                (k == "total_inactive_file" || k == "inactive_file").then(|| v.trim().parse::<u64>().ok())?
                            })
                        })
                        .unwrap_or(0);
                    let used = read(&dir.join(usage_file)).unwrap_or(0).saturating_sub(inactive);
                    best = Some((limit, used));
                }
            }
            if dir.as_path() == Path::new(root) || !dir.pop() {
                break;
            }
        }
    }
    best
}
#[cfg(not(target_os = "linux"))]
fn cgroup_memory() -> Option<(u64, u64)> {
    None
}

fn num_logical_on_machine() -> usize {
    match sysinfo::System::new() {
        Ok(mut sys) => {
            sys.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
            sys.cpus().len()
        }
        Err(_) => 0,
    }
}

fn budget_of(hw: &Hw, mem_mib: Option<u64>) -> (u64, String) {
    match mem_mib {
        Some(m) => (m.max(16) << 20, "--mem".into()),
        // half of what is free now, so the rest of the PC keeps working
        None => ((hw.avail_mem / 2).max(64 << 20), "half of available RAM".into()),
    }
}

/// Codec working memory for one thread, excluding the input block and output buffer.
/// Constants were fitted to measured peak RSS (see bench/memory.md).
fn codec_state(cfg: &Cfg, block: usize) -> u64 {
    let b = block as u64;
    match cfg.codec {
        CODEC_ZSTD => {
            let w = 1u64 << ceil_log2(block).clamp(17, 27);
            match cfg.level {
                ..=3 => (3 << 20) + w / 4,
                4..=9 => (24 << 20) + w / 2,
                10..=15 => (64 << 20) + w,
                _ => (128 << 20) + 2 * w,
            }
        }
        _ => {
            let dict = b.div_ceil(1 << 20).max(1).saturating_mul(1 << 20).min(cfg.dict as u64);
            (4 << 20) + dict * 21 / 2 // bt4 match finder: xz documents 674 MiB for a 64 MiB dictionary
        }
    }
}

#[derive(Clone, Debug)]
struct Plan {
    threads: usize,
    block: usize,
    dict: usize,
    batch: u64,
    dedup_cap: usize,
    est_peak: u64,
    budget: u64,
    budget_src: String,
    why: Vec<String>,
}

fn est_create(cfg: &Cfg, threads: usize, block: usize, batch: u64) -> u64 {
    let b = block as u64;
    // output buffer: zstd reserves its worst-case bound, LZMA output grows to about the compressed size
    let out = if cfg.codec == CODEC_LZMA { b / 2 } else { b };
    let per_thread = b + out + codec_state(cfg, block);
    // + the stream buffer being filled, one queued raw block, finished blocks waiting for the writer
    // + one read batch held twice (file data and its chunks) + fixed overhead
    threads as u64 * per_thread + 3 * b + 2 * batch + (32 << 20)
}

fn plan_create(cfg: &Cfg, hw: &Hw, tune: &TuneArgs, user_block: Option<usize>, input: u64) -> Plan {
    let (budget, budget_src) = budget_of(hw, tune.mem);
    let mut why = Vec::new();
    let user_t = tune.threads.map(|t| t.max(1));
    let min_block = (cfg.block / 32).max(1 << 20);
    let adapt = |t: usize| -> usize {
        match user_block {
            Some(b) => b,
            // small inputs: enough blocks for every thread, but not below a quarter of the preset
            None => cfg.block.min(((input / t as u64) as usize).max(cfg.block / 4)).max(1 << 20),
        }
    };
    let mut batch: u64 = (64u64 << 20).min(budget / 16).max(4 << 20);
    let mut t = user_t.unwrap_or(hw.logical).max(1);
    let mut block = adapt(t);
    let fits = |t: usize, b: usize, batch: u64| est_create(cfg, t, b, batch) <= budget;

    if !fits(t, block, batch) && user_t.is_none() && cfg.codec == CODEC_LZMA && hw.physical < t {
        // LZMA gains little from a second thread on the same core; drop those first
        t = hw.physical;
        block = adapt(t);
        why.push(format!("memory: using {t} physical cores instead of {} logical", hw.logical));
    }
    if !fits(t, block, batch) && user_block.is_none() {
        let before = block;
        while block > min_block && !fits(t, block, batch) {
            block = (block / 2).max(min_block);
        }
        why.push(format!("memory: block {} MiB -> {} MiB", before >> 20, block >> 20));
    }
    if !fits(t, block, batch) && user_t.is_none() {
        let before = t;
        while t > 1 && !fits(t, block, batch) {
            t -= 1;
        }
        why.push(format!("memory: threads {before} -> {t}"));
    }
    if !fits(t, block, batch) {
        batch = 4 << 20;
        why.push("memory: still over budget at the smallest settings".into());
    }
    // no point in more threads than blocks
    let blocks_est = (input.div_ceil(block as u64)).max(1) as usize + 1;
    if user_t.is_none() && t > blocks_est {
        why.push(format!("input is small: threads {t} -> {blocks_est}"));
        t = blocks_est;
    }
    let est = est_create(cfg, t, block, batch);
    // the dedup table may use a quarter of what is left (about 48 bytes per unique chunk)
    let dedup_cap = ((budget.saturating_sub(est) / 4) / 48).max(1 << 16) as usize;
    let dict = if cfg.codec == CODEC_LZMA { block.min(cfg.dict) } else { 0 };
    Plan { threads: t, block, dict, batch, dedup_cap, est_peak: est, budget, budget_src, why }
}

fn mib(n: u64) -> String {
    if n >= 10 << 30 { format!("{:.0} GiB", n as f64 / (1u64 << 30) as f64) }
    else if n >= 1 << 30 { format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64) }
    else { format!("{} MiB", n >> 20) }
}

fn print_hw(hw: &Hw) {
    eprintln!(
        "hardware : {} logical / {} physical cores, RAM {} total, {} available ({})",
        hw.logical, hw.physical, mib(hw.total_mem), mib(hw.avail_mem), hw.note
    );
}

// ---------------------------------------------------------------- create

struct InFile {
    src: PathBuf,
    entry: usize,
    size: u64,
    sort_key: (String, String),
}

struct ChunkOut {
    hash: [u8; 32],
    data: Vec<u8>,
}

fn chunk_bytes(data: &[u8]) -> Vec<ChunkOut> {
    if data.is_empty() {
        return Vec::new();
    }
    fastcdc::v2020::FastCDC::new(data, CDC_MIN, CDC_AVG, CDC_MAX)
        .map(|c| {
            let s = &data[c.offset..c.offset + c.length];
            ChunkOut { hash: *blake3::hash(s).as_bytes(), data: s.to_vec() }
        })
        .collect()
}

fn mtime_ns(m: &fs::Metadata) -> i64 {
    match m.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i64,
            Err(e) => -(e.duration().as_nanos() as i64),
        },
        Err(_) => 0,
    }
}

#[cfg(unix)]
fn mode_of(m: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o7777
}
#[cfg(not(unix))]
fn mode_of(m: &fs::Metadata) -> u32 {
    if m.permissions().readonly() { 0o444 } else { 0o644 }
}

/// Unicode NFC would be ideal for names from macOS; we store names exactly as the OS gives them.
fn arc_name(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str().ok_or_else(|| anyhow!("non UTF-8 name: {}", rel.display()))?),
            Component::CurDir => {}
            _ => bail!("unexpected path component in {}", rel.display()),
        }
    }
    Ok(parts.join("/"))
}

fn key16(h: &[u8; 32]) -> [u8; 16] {
    h[..16].try_into().unwrap()
}

struct Producer {
    cfg: Cfg,
    dedup: bool,
    seen: HashMap<[u8; 16], u32>,
    dedup_cap: usize,
    chunks: Vec<ChunkRec>,
    bufs: [(Option<u32>, Vec<u8>); 3],
    next_block: u32,
    tx: mpsc::SyncSender<(u32, Stream, Vec<u8>)>,
    dup_bytes: u64,
}

impl Producer {
    fn add(&mut self, stream: Stream, c: ChunkOut) -> Result<u32> {
        if self.dedup {
            if let Some(&id) = self.seen.get(&key16(&c.hash)) {
                self.dup_bytes += c.data.len() as u64;
                return Ok(id);
            }
        }
        let s = stream as usize;
        if self.bufs[s].0.is_none() {
            self.bufs[s].0 = Some(self.next_block);
            self.next_block += 1;
        }
        let block = self.bufs[s].0.unwrap();
        let id = self.chunks.len() as u32;
        self.chunks.push(ChunkRec {
            block,
            len: c.data.len() as u32,
            h: u32::from_le_bytes(c.hash[..4].try_into().unwrap()),
            off: self.bufs[s].1.len() as u32,
        });
        self.bufs[s].1.extend_from_slice(&c.data);
        if self.dedup && self.seen.len() < self.dedup_cap {
            self.seen.insert(key16(&c.hash), id);
        }
        if self.bufs[s].1.len() >= self.cfg.block {
            self.seal(stream)?;
        }
        Ok(id)
    }
    fn seal(&mut self, stream: Stream) -> Result<()> {
        let s = stream as usize;
        if let Some(id) = self.bufs[s].0.take() {
            let data = std::mem::take(&mut self.bufs[s].1);
            self.tx.send((id, stream, data)).map_err(|_| anyhow!("compression workers stopped"))?;
        }
        Ok(())
    }
}

pub struct CreateOpts {
    pub preset: Preset,
    pub level: Option<i32>,
    pub tune: TuneArgs,
    pub dry_run: bool,
    pub block_mib: Option<usize>,
    pub no_dedup: bool,
    pub no_bcj: bool,
    pub password: Option<String>,
    /// bytes per part, 0 = one file
    pub split: u64,
    pub progress: Arc<Progress>,
    pub quiet: bool,
}

pub fn create(archive: &Path, inputs: &[PathBuf], o: &CreateOpts) -> Result<Vec<PathBuf>> {
    let (preset, level, tune, dry_run, block_mib, no_dedup, no_bcj, password) =
        (o.preset, o.level, &o.tune, o.dry_run, o.block_mib, o.no_dedup, o.no_bcj, o.password.clone());
    let prog = o.progress.clone();
    let t0 = Instant::now();
    let mut cfg = preset_cfg(preset);
    if let Some(l) = level {
        cfg.level = l;
    }
    if no_bcj {
        cfg.bcj = false;
    }

    // ---- scan
    let mut entries: Vec<Entry> = Vec::new();
    let mut files: Vec<InFile> = Vec::new();
    let out_canon = archive.parent().map(|p| if p.as_os_str().is_empty() { Path::new(".") } else { p });
    let out_canon = out_canon
        .and_then(|p| fs::canonicalize(p).ok())
        .map(|p| p.join(archive.file_name().unwrap_or_default()));
    for input in inputs {
        let meta = fs::symlink_metadata(input).with_context(|| format!("cannot read {}", input.display()))?;
        let canon = fs::canonicalize(input)?;
        let root_name = canon
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("root"));
        let base = canon.parent().map(Path::to_path_buf).unwrap_or_else(|| canon.clone());
        let walker: Box<dyn Iterator<Item = walkdir::Result<walkdir::DirEntry>>> = if meta.is_dir() {
            Box::new(walkdir::WalkDir::new(&canon).follow_links(false).sort_by_file_name().into_iter())
        } else {
            Box::new(walkdir::WalkDir::new(&canon).follow_links(false).into_iter())
        };
        for de in walker {
            let de = de?;
            let p = de.path();
            if Some(p.to_path_buf()) == out_canon {
                continue;
            }
            let rel = p.strip_prefix(&base).unwrap_or(&root_name);
            let name = arc_name(rel)?;
            let m = de.metadata()?;
            let ft = de.file_type();
            let mut e = Entry {
                path: name,
                kind: KIND_FILE,
                mode: mode_of(&m),
                mtime_ns: mtime_ns(&m),
                size: 0,
                link: String::new(),
                refs: Vec::new(),
            };
            if ft.is_dir() {
                e.kind = KIND_DIR;
            } else if ft.is_symlink() {
                e.kind = KIND_LINK;
                e.link = fs::read_link(p)?.to_string_lossy().into_owned();
            } else if ft.is_file() {
                e.size = m.len();
                let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
                let fname = p.file_name().and_then(|x| x.to_str()).unwrap_or("").to_string();
                files.push(InFile { src: p.to_path_buf(), entry: entries.len(), size: e.size, sort_key: (ext, fname) });
            } else {
                continue; // sockets, devices
            }
            entries.push(e);
        }
    }
    // Group similar files together (7-Zip does the same): by extension, then by name.
    files.sort_by(|a, b| a.sort_key.cmp(&b.sort_key).then_with(|| a.src.cmp(&b.src)));
    let total_in: u64 = files.iter().map(|f| f.size).sum();
    let hw = detect_hw(&tune.sim)?;
    let plan = plan_create(&cfg, &hw, tune, block_mib.map(|b| b.max(1) << 20), total_in);
    cfg.block = plan.block;
    if plan.dict > 0 {
        cfg.dict = plan.dict;
    }
    let threads = plan.threads;
    if tune.verbose || dry_run {
        print_hw(&hw);
        eprintln!("input    : {} files, {}", files.len(), mib(total_in));
        eprintln!("budget   : {} ({})", mib(plan.budget), plan.budget_src);
        let codec = match cfg.codec {
            CODEC_ZSTD => format!("zstd level {}", cfg.level),
            _ => format!("LZMA2 preset {}{}", cfg.level & 0xff, if cfg.level < 0 { "e" } else { "" }),
        };
        eprintln!(
            "plan     : {codec}, {} thread(s), block {} MiB{}, read batch {} MiB, dedup table up to {} chunks",
            threads,
            plan.block >> 20,
            if plan.dict > 0 { format!(", dictionary {} MiB", plan.dict >> 20) } else { String::new() },
            plan.batch >> 20,
            plan.dedup_cap
        );
        eprintln!("memory   : about {} at peak", mib(plan.est_peak));
        for w in &plan.why {
            eprintln!("adjusted : {w}");
        }
    }
    if dry_run {
        return Ok(Vec::new());
    }
    let batch_bytes = plan.batch;
    prog.total.store(total_in, Relaxed);

    // ---- output + crypto
    let mut out = SplitWriter::create(archive, o.split)?;
    out.write_all(MAGIC)?;
    let crypto = match &password {
        Some(pw) => {
            let mut salt = [0u8; 16];
            getrandom::fill(&mut salt).map_err(|e| anyhow!("rng: {e}"))?;
            out.write_all(&[FLAG_ENCRYPTED])?;
            out.write_all(&salt)?;
            Some(Arc::new(Crypto::new(pw, &salt)?))
        }
        None => {
            out.write_all(&[0])?;
            None
        }
    };
    let mut pos = out.position();

    // ---- pipeline: producer (this scope) -> workers -> writer (main thread)
    let (raw_tx, raw_rx) = mpsc::sync_channel::<(u32, Stream, Vec<u8>)>(1);
    let raw_rx = Arc::new(Mutex::new(raw_rx));
    let (done_tx, done_rx) = mpsc::sync_channel::<Result<(u32, BlockRec, Vec<u8>)>>(2);
    let mut workers = Vec::new();
    for _ in 0..threads {
        let rx = Arc::clone(&raw_rx);
        let tx = done_tx.clone();
        let crypto = crypto.clone();
        workers.push(std::thread::spawn(move || {
            loop {
                let job = rx.lock().unwrap().recv();
                let Ok((id, stream, data)) = job else { break };
                let rsize = data.len() as u64;
                let res = compress_block(&cfg, data, stream == Stream::Store, stream == Stream::Exe).and_then(
                    |(c, codec, filter)| {
                        let c = match &crypto {
                            Some(k) => k.seal(&block_aad(id), &c)?,
                            None => c,
                        };
                        Ok((id, BlockRec { offset: 0, csize: c.len() as u64, rsize, codec, filter }, c))
                    },
                );
                if tx.send(res).is_err() {
                    break;
                }
            }
        }));
    }
    drop(done_tx);

    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build()?;
    let prog2 = prog.clone();
    let producer = std::thread::spawn(move || -> Result<(Vec<ChunkRec>, Vec<Entry>, u64)> {
        let prog = prog2;
        let mut pr = Producer {
            cfg,
            dedup: !no_dedup,
            seen: HashMap::new(),
            dedup_cap: plan.dedup_cap,
            chunks: Vec::new(),
            bufs: [(None, Vec::new()), (None, Vec::new()), (None, Vec::new())],
            next_block: 0,
            tx: raw_tx,
            dup_bytes: 0,
        };
        let mut i = 0;
        while i < files.len() {
            prog.check()?;
            if files[i].size > BIG_FILE {
                // stream a big file chunk by chunk
                let f = &files[i];
                let mut fh = File::open(&f.src).with_context(|| format!("cannot open {}", f.src.display()))?;
                let mut head = vec![0u8; 64 * 1024];
                let n = read_full(&mut fh, &mut head)?;
                head.truncate(n);
                let stream = classify(&f.src, &head, f.size);
                fh.seek(SeekFrom::Start(0))?;
                let mut refs = Vec::new();
                let mut got = 0u64;
                *prog.current.lock().unwrap() = entries[f.entry].path.clone();
                for c in fastcdc::v2020::StreamCDC::new(fh, CDC_MIN, CDC_AVG, CDC_MAX) {
                    prog.check()?;
                    let c = c.map_err(|e| anyhow!("reading {}: {e:?}", f.src.display()))?;
                    got += c.length as u64;
                    prog.done.fetch_add(c.length as u64, Relaxed);
                    let h = *blake3::hash(&c.data).as_bytes();
                    refs.push(pr.add(stream, ChunkOut { hash: h, data: c.data })?);
                }
                entries[f.entry].size = got; // file may have changed while reading
                entries[f.entry].refs = refs;
                i += 1;
                continue;
            }
            // batch of small files: read + chunk + hash in parallel, then assign in order
            let mut j = i;
            let mut bytes = 0u64;
            while j < files.len() && j - i < BATCH_FILES && bytes < batch_bytes && files[j].size <= BIG_FILE {
                bytes += files[j].size;
                j += 1;
            }
            let batch = &files[i..j];
            let results: Vec<Result<(Stream, Vec<ChunkOut>)>> = pool.install(|| {
                batch
                    .par_iter()
                    .map(|f| {
                        let data = fs::read(&f.src).with_context(|| format!("cannot read {}", f.src.display()))?;
                        let stream = classify(&f.src, &data[..data.len().min(64 * 1024)], data.len() as u64);
                        Ok((stream, chunk_bytes(&data)))
                    })
                    .collect()
            });
            for (f, r) in batch.iter().zip(results) {
                let (stream, chunks) = r?;
                prog.done.fetch_add(f.size, Relaxed);
                *prog.current.lock().unwrap() = entries[f.entry].path.clone();
                let mut refs = Vec::with_capacity(chunks.len());
                let mut got = 0u64;
                for c in chunks {
                    got += c.data.len() as u64;
                    refs.push(pr.add(stream, c)?);
                }
                entries[f.entry].size = got;
                entries[f.entry].refs = refs;
            }
            i = j;
        }
        for s in [Stream::General, Stream::Exe, Stream::Store] {
            pr.seal(s)?;
        }
        Ok((pr.chunks, entries, pr.dup_bytes))
    });

    let mut blocks: Vec<BlockRec> = Vec::new();
    let mut err: Option<anyhow::Error> = None;
    for r in done_rx {
        match r {
            Ok((id, mut rec, data)) => {
                rec.offset = pos;
                out.write_all(&data)?;
                pos += data.len() as u64;
                let id = id as usize;
                if blocks.len() <= id {
                    blocks.resize(id + 1, BlockRec::default());
                }
                blocks[id] = rec;
            }
            Err(e) => {
                err.get_or_insert(e);
            }
        }
    }
    for w in workers {
        let _ = w.join();
    }
    let (chunks, entries, dup_bytes) = producer.join().map_err(|_| anyhow!("producer panicked"))??;
    if let Some(e) = err {
        return Err(e);
    }
    let nblocks = chunks.iter().map(|c| c.block + 1).max().unwrap_or(0) as usize;
    blocks.resize(nblocks.max(blocks.len()), BlockRec::default());

    let ix = Index { blocks, chunks, entries };
    let raw = encode_index(&ix);
    let mut packed = zstd::bulk::compress(&raw, 19)?;
    if let Some(k) = &crypto {
        packed = k.seal(b"index", &packed)?;
    }
    out.write_all(&packed)?;
    out.write_all(&pos.to_le_bytes())?;
    out.write_all(&(packed.len() as u64).to_le_bytes())?;
    out.write_all(&(raw.len() as u64).to_le_bytes())?;
    out.write_all(FOOTER_MAGIC)?;
    let total_out = out.position();
    let parts = out.finish()?;

    let el = t0.elapsed().as_secs_f64();
    if !o.quiet { eprintln!(
        "{} files, {} -> {} ({:.2}%), dedup saved {}, {} blocks, index {}, {:.2}s ({:.0} MB/s)",
        ix.entries.iter().filter(|e| e.kind == KIND_FILE).count(),
        human(total_in),
        human(total_out),
        if total_in > 0 { total_out as f64 * 100.0 / total_in as f64 } else { 0.0 },
        human(dup_bytes),
        ix.blocks.len(),
        human(packed.len() as u64),
        el,
        total_in as f64 / 1e6 / el.max(1e-9)
    ); }
    if parts.len() > 1 && !o.quiet {
        eprintln!("written as {} parts: {} ...", parts.len(), parts[0].display());
    }
    Ok(parts)
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = r.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

fn human(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.1} KB", f / 1e3)
    } else {
        format!("{n} B")
    }
}

// ---------------------------------------------------------------- open / extract

struct Opened {
    vol: Volumes,
    ix: Index,
    crypto: Option<Crypto>,
}

fn open_archive(path: &Path, password: Option<String>) -> Result<Opened> {
    let vol = Volumes::open(path)?;
    let len = vol.len();
    if len < 9 + 32 {
        bail!("archive truncated");
    }
    let mut head = [0u8; 25];
    vol.read_at(&mut head[..(len as usize).min(25)], 0)?;
    if &head[..8] != MAGIC && &head[..8] != OLD_MAGIC {
        bail!("not a Doozip archive");
    }
    let crypto = if head[8] & FLAG_ENCRYPTED != 0 {
        let salt: [u8; 16] = head[9..25].try_into()?;
        let pw = password.ok_or_else(|| anyhow!(NEED_PASSWORD))?;
        Some(Crypto::new(&pw, &salt)?)
    } else {
        None
    };
    let mut foot = [0u8; 32];
    vol.read_at(&mut foot, len - 32)?;
    if &foot[24..] != FOOTER_MAGIC && &foot[24..] != OLD_FOOTER_MAGIC {
        bail!("archive footer missing (truncated, damaged, or a split part is missing)");
    }
    let ioff = u64::from_le_bytes(foot[0..8].try_into()?);
    let ilen = u64::from_le_bytes(foot[8..16].try_into()?);
    let iraw = u64::from_le_bytes(foot[16..24].try_into()?);
    if ioff.checked_add(ilen).is_none_or(|e| e > len - 32) || iraw > (1 << 34) {
        bail!("bad index location");
    }
    let mut packed = vec![0u8; ilen as usize];
    vol.read_at(&mut packed, ioff)?;
    if let Some(k) = &crypto {
        packed = k.open(b"index", &packed)?;
    }
    let raw = zstd::bulk::decompress(&packed, iraw as usize)?;
    let ix = decode_index(&raw)?;
    for b in &ix.blocks {
        if b.offset.checked_add(b.csize).is_none_or(|e| e > ioff) {
            bail!("bad block location");
        }
    }
    Ok(Opened { vol, ix, crypto })
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}
#[cfg(windows)]
fn read_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}
#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}
#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn load_block(o: &Opened, id: usize) -> Result<Vec<u8>> {
    let b = &o.ix.blocks[id];
    let mut data = vec![0u8; b.csize as usize];
    o.vol.read_at(&mut data, b.offset)?;
    if let Some(k) = &o.crypto {
        data = k.open(&block_aad(id as u32), &data)?;
    }
    decompress_block(b, data).with_context(|| format!("block {id} is damaged"))
}

/// Reject absolute paths and `..` so an archive cannot write outside the target folder.
fn safe_rel(name: &str) -> Result<PathBuf> {
    let mut p = PathBuf::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => bail!("unsafe path in archive: {name}"),
            s if s.contains('\\') || s.contains(':') && cfg!(windows) => bail!("unsafe path in archive: {name}"),
            s => p.push(s),
        }
    }
    if p.as_os_str().is_empty() {
        bail!("empty path in archive");
    }
    Ok(p)
}

/// (entry index, offset in file, offset in block, length, hash)
type Task = (usize, u64, u32, u32, u32);

fn plan(ix: &Index) -> Vec<Vec<Task>> {
    let mut per_block: Vec<Vec<Task>> = vec![Vec::new(); ix.blocks.len()];
    for (ei, e) in ix.entries.iter().enumerate() {
        let mut off = 0u64;
        for &r in &e.refs {
            let c = &ix.chunks[r as usize];
            per_block[c.block as usize].push((ei, off, c.off, c.len, c.h));
            off += c.len as u64;
        }
    }
    per_block
}

fn check_chunk(data: &[u8], h: u32, name: &str) -> Result<()> {
    let got = u32::from_le_bytes(blake3::hash(data).as_bytes()[..4].try_into().unwrap());
    if got != h {
        bail!("checksum mismatch in {name}");
    }
    Ok(())
}

fn extract_doz(archive: &Path, opts: &ExtractOpts) -> Result<ExtractResult> {
    let o = open_archive(archive, opts.password.clone())?;
    let ix = &o.ix;
    let tune = &opts.tune;
    let write = opts.write;
    let out_dir = &opts.out_dir;
    let prog = &opts.progress;
    let threads = {
        let hw = detect_hw(&tune.sim)?;
        let (budget, src) = budget_of(&hw, tune.mem);
        // one block in flight per thread: compressed + raw + LZMA dictionary (at most the block)
        let per = ix
            .blocks
            .iter()
            .map(|b| b.csize + b.rsize + if b.codec == CODEC_LZMA { b.rsize } else { 1 << 20 })
            .max()
            .unwrap_or(1 << 20);
        let fit = ((budget.saturating_sub(32 << 20)) / per.max(1)).max(1) as usize;
        let want = tune.threads.unwrap_or(hw.logical).max(1);
        let t = if tune.threads.is_some() { want } else { want.min(fit).min(ix.blocks.len().max(1)) };
        if tune.verbose {
            print_hw(&hw);
            eprintln!("budget   : {} ({src})", mib(budget));
            eprintln!(
                "plan     : {t} thread(s), largest block needs {} per thread, about {} at peak",
                mib(per),
                mib(per * t as u64 + (32 << 20))
            );
        }
        t
    };
    let rels: Vec<PathBuf> = ix.entries.iter().map(|e| safe_rel(&e.path)).collect::<Result<_>>()?;
    let total: u64 = ix.entries.iter().filter(|e| e.kind == KIND_FILE).map(|e| e.size).sum();
    prog.total.store(total, Relaxed);
    // destination of each entry; None = skipped because it already exists
    let mut dsts: Vec<Option<PathBuf>> = vec![None; ix.entries.len()];
    let mut skipped = 0usize;
    if write {
        fs::create_dir_all(out_dir)?;
        let mut res = Resolver::new(opts.conflict, opts.ask);
        for (i, (e, rel)) in ix.entries.iter().zip(&rels).enumerate() {
            prog.check()?;
            let dst = out_dir.join(rel);
            match e.kind {
                KIND_DIR => {
                    fs::create_dir_all(&dst)?;
                    dsts[i] = Some(dst);
                }
                KIND_FILE => match res.resolve(&dst)? {
                    None => {
                        skipped += 1;
                        prog.done.fetch_add(e.size, Relaxed);
                    }
                    Some(d) => {
                        if let Some(p) = d.parent() {
                            fs::create_dir_all(p)?;
                        }
                        if fs::symlink_metadata(&d).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                            fs::remove_file(&d)?; // never write through a symlink
                        }
                        let f = File::create(&d).with_context(|| format!("cannot create {}", d.display()))?;
                        f.set_len(e.size)?;
                        dsts[i] = Some(d);
                    }
                },
                _ => {
                    if fs::symlink_metadata(&dst).is_err() {
                        dsts[i] = Some(dst);
                    }
                }
            }
        }
    }
    let mut per_block = plan(ix);
    if write {
        for tasks in per_block.iter_mut() {
            tasks.retain(|t| dsts[t.0].is_some());
        }
    }
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build()?;
    let order: Vec<usize> = {
        // largest blocks first for better load balance
        let mut v: Vec<usize> = (0..ix.blocks.len()).filter(|&i| !per_block[i].is_empty()).collect();
        v.sort_by_key(|&i| std::cmp::Reverse(ix.blocks[i].rsize));
        v
    };
    pool.install(|| {
        order.par_iter().try_for_each(|&bi| -> Result<()> {
            prog.check()?;
            let data = load_block(&o, bi)?;
            let mut cur: Option<(usize, File)> = None;
            for &(ei, foff, boff, len, h) in &per_block[bi] {
                let s = data
                    .get(boff as usize..boff as usize + len as usize)
                    .ok_or_else(|| anyhow!("chunk outside block"))?;
                check_chunk(s, h, &ix.entries[ei].path)?;
                if write {
                    if cur.as_ref().map(|c| c.0) != Some(ei) {
                        let dst = dsts[ei].as_ref().unwrap();
                        cur = Some((ei, OpenOptions::new().write(true).open(dst)?));
                        *prog.current.lock().unwrap() = ix.entries[ei].path.clone();
                    }
                    write_at(&cur.as_ref().unwrap().1, s, foff)?;
                }
                prog.done.fetch_add(len as u64, Relaxed);
            }
            Ok(())
        })
    })?;
    let mut nfiles = 0;
    let mut bytes = 0u64;
    for (i, (e, rel)) in ix.entries.iter().zip(&rels).enumerate() {
        if e.kind == KIND_FILE && (!write || dsts[i].is_some()) {
            nfiles += 1;
            bytes += e.size;
        }
        if !write {
            continue;
        }
        let Some(dst) = &dsts[i] else { continue };
        match e.kind {
            KIND_FILE => {
                let f = OpenOptions::new().write(true).open(dst)?;
                f.set_modified(ns_to_time(e.mtime_ns)).with_context(|| format!("set time on {}", dst.display()))?;
                drop(f);
                set_mode(dst, e.mode);
            }
            KIND_LINK => make_link(&e.link, rel, dst)?,
            _ => {}
        }
    }
    if write {
        // directory times last, after their contents are written
        for (i, e) in ix.entries.iter().enumerate().rev() {
            if e.kind == KIND_DIR {
                if let Some(dst) = &dsts[i] {
                    set_mode(dst, e.mode | 0o700);
                    if let Ok(f) = File::open(dst) {
                        let _ = f.set_modified(ns_to_time(e.mtime_ns));
                    }
                }
            }
        }
    }
    Ok(ExtractResult { files: nfiles, bytes, skipped, out_dir: out_dir.clone() })
}

fn ns_to_time(ns: i64) -> SystemTime {
    if ns >= 0 { UNIX_EPOCH + Duration::from_nanos(ns as u64) } else { UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs()) }
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode & 0o777));
}
#[cfg(not(unix))]
fn set_mode(p: &Path, mode: u32) {
    if mode & 0o222 == 0 {
        if let Ok(m) = fs::metadata(p) {
            let mut perm = m.permissions();
            perm.set_readonly(true);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

/// A link may point anywhere inside the extracted tree, never outside it.
#[cfg_attr(not(unix), allow(dead_code))]
fn link_stays_inside(rel: &Path, target: &str) -> bool {
    if target.starts_with('/') || target.contains('\\') {
        return false;
    }
    let mut depth = rel.components().count() as i64 - 1; // depth of the link's folder
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

#[cfg(unix)]
fn make_link(target: &str, rel: &Path, dst: &Path) -> Result<()> {
    if !link_stays_inside(rel, target) {
        eprintln!("skipped symlink {} -> {} (points outside the archive)", dst.display(), target);
        return Ok(());
    }
    let _ = fs::remove_file(dst);
    std::os::unix::fs::symlink(target, dst)?;
    Ok(())
}
#[cfg(not(unix))]
fn make_link(target: &str, _rel: &Path, dst: &Path) -> Result<()> {
    eprintln!("skipped symlink {} -> {}", dst.display(), target);
    Ok(())
}

fn list(archive: &Path, password: Option<String>) -> Result<()> {
    let o = open_archive(archive, password)?;
    let mut total = 0u64;
    let mut n = 0;
    for e in &o.ix.entries {
        let k = match e.kind {
            KIND_DIR => 'd',
            KIND_LINK => 'l',
            _ => '-',
        };
        println!("{k} {:>12}  {}{}", e.size, e.path, if e.kind == KIND_LINK { format!(" -> {}", e.link) } else { String::new() });
        if e.kind == KIND_FILE {
            total += e.size;
            n += 1;
        }
    }
    let unique: u64 = o.ix.chunks.iter().map(|c| c.len as u64).sum();
    let packed = o.vol.len();
    println!(
        "{n} files, {} original, {} after dedup, {} archive, {} blocks",
        human(total),
        human(unique),
        human(packed),
        o.ix.blocks.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bcj_roundtrip() {
        let mut x: u64 = 12345;
        for len in [0usize, 4, 5, 6, 100, 4096, 1 << 20] {
            let mut v = vec![0u8; len];
            for b in v.iter_mut() {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                *b = match x % 5 { 0 => 0xE8, 1 => 0x00, 2 => 0xFF, 3 => 0xE9, _ => x as u8 };
            }
            let orig = v.clone();
            bcj_x86(&mut v, true);
            bcj_x86(&mut v, false);
            assert_eq!(v, orig);
        }
    }
    #[test]
    fn rejects_unsafe_paths() {
        assert!(safe_rel("../x").is_err());
        assert!(safe_rel("a/../../x").is_err());
        assert!(safe_rel("a/b").is_ok());
        assert!(link_stays_inside(Path::new("in/a/b/link"), "../a/dickens"));
        assert!(!link_stays_inside(Path::new("in/link"), "../../etc/passwd"));
        assert!(!link_stays_inside(Path::new("in/link"), "/etc/passwd"));
    }
}

#[cfg(windows)]
fn cli_ask(p: &Path) -> Decision {
    // doozip.exe is a windowed program attached to the console; reading the console here would
    // fight with cmd.exe for input, so ask in a dialog instead
    gui::ask_conflict(p)
}

#[cfg(not(windows))]
fn cli_ask(p: &Path) -> Decision {
    eprint!("{} exists. [o]verwrite [s]kip [r]ename, [O/S/R] for all, [c]ancel: ", p.display());
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return Decision::Cancel;
    }
    match line.trim() {
        "o" => Decision::Overwrite,
        "O" => Decision::OverwriteAll,
        "s" => Decision::Skip,
        "S" => Decision::SkipAll,
        "r" => Decision::Rename,
        "R" => Decision::RenameAll,
        _ => Decision::Cancel,
    }
}

fn run_extract(archive: &Path, base: &Path, dest: Dest, existing: Conflict, tune: TuneArgs, password: Option<String>) -> Result<()> {
    let out_dir = if dest == Dest::Here { base.to_path_buf() } else { target_dir(archive, base, dest, &archive_names(archive, &password)?) };
    let ask: AskFn = &cli_ask;
    let opts = ExtractOpts {
        out_dir,
        tune,
        password,
        write: true,
        conflict: existing,
        ask: Some(ask),
        progress: Arc::new(Progress::default()),
        quiet: false,
    };
    extract_any(archive, &opts).map(|_| ())
}

/// Show a fatal error: in the console when there is one, otherwise in a message box.
pub fn report_error(e: &anyhow::Error) {
    #[cfg(windows)]
    if !console::attached() {
        gui::error_box(&format!("{e:#}"));
        return;
    }
    eprintln!("Error: {e:#}");
}

/// doozip.exe is built as a windowed program so the Explorer menu opens no console window.
/// When it is started from cmd or PowerShell it attaches to that console for its output.
pub mod console {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ATTACHED: AtomicBool = AtomicBool::new(false);

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(pid: u32) -> i32;
    }

    pub fn init() {
        #[cfg(windows)]
        {
            const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
            if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
                ATTACHED.store(true, Ordering::Relaxed);
                eprintln!(); // start below the prompt that cmd.exe has already printed
            }
        }
        #[cfg(not(windows))]
        ATTACHED.store(true, Ordering::Relaxed);
    }

    pub fn attached() -> bool {
        ATTACHED.load(Ordering::Relaxed)
    }
}

#[cfg(not(windows))]
fn windows_only() -> Result<()> {
    bail!("this command is for Windows")
}

/// Entry point of doozip.exe, for both the command line and the Explorer menu.
pub fn cli_main() -> Result<()> {
    console::init();
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) if console::attached() => e.exit(),
        Err(e) => bail!("{e}"),
    };
    #[cfg(windows)]
    {
        if cli.install {
            return gui::install(cli.in_place);
        }
        if cli.uninstall {
            return gui::uninstall();
        }
    }
    #[cfg(not(windows))]
    if cli.install || cli.uninstall {
        return windows_only();
    }
    let Some(cmd) = cli.cmd else {
        if !cli.dropped.is_empty() {
            #[cfg(windows)]
            return gui::run("drop", &cli.dropped);
            #[cfg(not(windows))]
            return windows_only();
        }
        // double-clicked in Explorer: offer to register the menu, or show settings
        #[cfg(windows)]
        if !console::attached() {
            return gui::run("home", &[]);
        }
        use clap::CommandFactory;
        Cli::command().print_help()?;
        return Ok(());
    };
    match cmd {
        Cmd::C { archive, inputs, mode, level, tune, dry_run, block, no_dedup, no_bcj, password, split } => {
            let split = match split {
                Some(s) => split::parse_size(&s).ok_or_else(|| anyhow!("bad --split size {s} (use e.g. 100M, 4G; at least 64K)"))?,
                None => 0,
            };
            let o = CreateOpts {
                preset: mode,
                level,
                tune,
                dry_run,
                block_mib: block,
                no_dedup,
                no_bcj,
                password: password_from(&password),
                split,
                progress: Arc::new(Progress::default()),
                quiet: false,
            };
            create(&archive, &inputs, &o).map(|_| ())
        }
        Cmd::X { archive, out, dest, existing, tune, password } => {
            run_extract(&archive, &out, dest, existing, tune, password_from(&password))
        }
        Cmd::T { archive, tune, password } => {
            let opts = ExtractOpts {
                out_dir: PathBuf::from("."),
                tune,
                password: password_from(&password),
                write: false,
                conflict: Conflict::Overwrite,
                ask: None,
                progress: Arc::new(Progress::default()),
                quiet: false,
            };
            extract_any(&archive, &opts).map(|_| ())
        }
        Cmd::L { archive, password } => {
            let password = password_from(&password);
            match formats::detect(&archive)? {
                formats::Kind::Doz => list(&archive, password),
                k => {
                    for n in formats::list_names(&archive, k, &password)? {
                        println!("{n}");
                    }
                    Ok(())
                }
            }
        }
        #[cfg(windows)]
        Cmd::Install { in_place } => gui::install(in_place),
        #[cfg(windows)]
        Cmd::Uninstall => gui::uninstall(),
        #[cfg(windows)]
        Cmd::Settings => gui::run("settings", &[]),
        #[cfg(windows)]
        Cmd::Gui { action, paths } => gui::run(&action, &paths),
        #[cfg(not(windows))]
        Cmd::Install { .. } | Cmd::Uninstall | Cmd::Settings | Cmd::Gui { .. } => windows_only(),
    }
}
