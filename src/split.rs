//! Multi-volume archives: `name.doz.001`, `name.doz.002`, ... are one byte stream cut into parts.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Writes one logical stream, starting a new part every `part_size` bytes (0 = one file).
pub struct SplitWriter {
    base: PathBuf,
    part_size: u64,
    cur: Option<BufWriter<File>>,
    in_cur: u64,
    pos: u64,
    pub paths: Vec<PathBuf>,
    /// while armed, dropping the writer deletes what it wrote (failed or cancelled job)
    armed: bool,
}

pub fn part_path(base: &Path, n: usize) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(format!(".{n:03}"));
    PathBuf::from(s)
}

impl SplitWriter {
    pub fn create(base: &Path, part_size: u64) -> Result<Self> {
        let mut w = SplitWriter { base: base.to_path_buf(), part_size, cur: None, in_cur: 0, pos: 0, paths: Vec::new(), armed: true };
        w.next_part()?;
        Ok(w)
    }
    fn next_part(&mut self) -> Result<()> {
        if let Some(mut f) = self.cur.take() {
            f.flush()?;
        }
        let p = if self.part_size == 0 { self.base.clone() } else { part_path(&self.base, self.paths.len() + 1) };
        let f = File::create(&p).with_context(|| format!("cannot create {}", p.display()))?;
        self.paths.push(p);
        self.cur = Some(BufWriter::with_capacity(1 << 20, f));
        self.in_cur = 0;
        Ok(())
    }
    pub fn position(&self) -> u64 {
        self.pos
    }
    /// Flush and keep the parts.
    pub fn finish(mut self) -> Result<Vec<PathBuf>> {
        if let Some(mut f) = self.cur.take() {
            f.flush()?;
        }
        self.armed = false;
        Ok(std::mem::take(&mut self.paths))
    }
}

impl Drop for SplitWriter {
    fn drop(&mut self) {
        if self.armed {
            self.cur.take();
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

impl Write for SplitWriter {
    fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            if self.part_size > 0 && self.in_cur >= self.part_size {
                self.next_part().map_err(std::io::Error::other)?;
            }
            let room = if self.part_size == 0 { buf.len() as u64 } else { self.part_size - self.in_cur };
            let n = (buf.len() as u64).min(room) as usize;
            self.cur.as_mut().unwrap().write_all(&buf[..n])?;
            self.in_cur += n as u64;
            self.pos += n as u64;
            buf = &buf[n..];
        }
        Ok(total)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self.cur.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

/// Read side: the parts of an archive seen as one byte range.
pub struct Volumes {
    parts: Vec<(File, u64, u64)>, // file, start offset, length
    len: u64,
    #[allow(dead_code)]
    pub paths: Vec<PathBuf>,
}

impl Volumes {
    /// Accepts `x.doz`, `x.doz.001` (or any part number) and finds the remaining parts.
    pub fn open(path: &Path) -> Result<Self> {
        let s = path.to_string_lossy();
        let base: Option<PathBuf> = match s.rsplit_once('.') {
            Some((b, n)) if n.len() == 3 && n.bytes().all(|c| c.is_ascii_digit()) => Some(PathBuf::from(b)),
            _ if !path.exists() && part_path(path, 1).exists() => Some(path.to_path_buf()),
            _ => None,
        };
        let paths: Vec<PathBuf> = match base {
            Some(b) => {
                let mut v = Vec::new();
                let mut n = 1;
                while part_path(&b, n).exists() {
                    v.push(part_path(&b, n));
                    n += 1;
                }
                if v.is_empty() {
                    bail!("cannot find {}", part_path(&b, 1).display());
                }
                v
            }
            None => vec![path.to_path_buf()],
        };
        let mut parts = Vec::new();
        let mut start = 0u64;
        for p in &paths {
            let f = File::open(p).with_context(|| format!("cannot open {}", p.display()))?;
            let l = f.metadata()?.len();
            parts.push((f, start, l));
            start += l;
        }
        Ok(Volumes { parts, len: start, paths })
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn read_at(&self, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
        if off + buf.len() as u64 > self.len {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut i = self.parts.partition_point(|p| p.1 + p.2 <= off);
        while !buf.is_empty() {
            let (f, start, len) = &self.parts[i];
            let local = off - start;
            let n = ((len - local) as usize).min(buf.len());
            crate::read_at(f, &mut buf[..n], local)?;
            buf = &mut buf[n..];
            off += n as u64;
            i += 1;
        }
        Ok(())
    }
}

/// "100M", "4G", "700m", "25600K" -> bytes
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last()? {
        'G' | 'g' => (&s[..s.len() - 1], 1u64 << 30),
        'M' | 'm' => (&s[..s.len() - 1], 1 << 20),
        'K' | 'k' => (&s[..s.len() - 1], 1 << 10),
        _ => (s, 1),
    };
    num.trim().parse::<f64>().ok().map(|n| (n * mul as f64) as u64).filter(|&n| n >= 64 * 1024)
}
