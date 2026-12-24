#![cfg_attr(not(windows), allow(dead_code))]
//! Platform-neutral parts of the desktop integration (settings, multi-select gathering,
//! default names), kept here so they can be tested on any OS.

use crate::{Conflict, Preset, free_name};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub const APP: &str = "Doozip";

pub fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

// ---------------------------------------------------------------- settings

#[derive(Clone, Debug)]
pub struct Settings {
    pub default_dir: Option<PathBuf>,
    pub open_after_extract: bool,
    pub show_after_compress: bool,
    pub mode: Preset,
    pub conflict: Conflict,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            default_dir: None,
            open_after_extract: true,
            show_after_compress: false,
            mode: Preset::Normal,
            conflict: Conflict::Ask,
        }
    }
}

pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join(APP).join("settings.ini")
}

pub const MODES: [(Preset, &str); 4] = [
    (Preset::Fast, "빠르게 (zstd 3)"),
    (Preset::Normal, "보통 (zstd 9, 권장)"),
    (Preset::Max, "최대 압축 (LZMA2)"),
    (Preset::Ultra, "최고 압축 (LZMA2, 가장 느림)"),
];
pub const CONFLICTS: [(Conflict, &str); 4] = [
    (Conflict::Ask, "항상 묻기"),
    (Conflict::Overwrite, "덮어쓰기"),
    (Conflict::Skip, "건너뛰기"),
    (Conflict::Rename, "이름 바꾸기"),
];
pub const SPLITS: [(u64, &str); 6] = [
    (0, "분할 안 함"),
    (10 << 20, "10 MB"),
    (25 << 20, "25 MB (메일 첨부)"),
    (100 << 20, "100 MB"),
    (700 << 20, "700 MB (CD)"),
    (4000 << 20, "4000 MB (FAT32 USB)"),
];

impl Settings {
    pub fn load() -> Settings {
        let mut s = Settings::default();
        let Ok(text) = fs::read_to_string(settings_path()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "default_dir" if !v.is_empty() => s.default_dir = Some(PathBuf::from(v)),
                "open_after_extract" => s.open_after_extract = v == "1",
                "show_after_compress" => s.show_after_compress = v == "1",
                "mode" => s.mode = MODES.iter().map(|m| m.0).find(|p| format!("{p:?}") == v).unwrap_or(s.mode),
                "conflict" => s.conflict = CONFLICTS.iter().map(|c| c.0).find(|c| format!("{c:?}") == v).unwrap_or(s.conflict),
                _ => {}
            }
        }
        s
    }
    pub fn save(&self) -> Result<()> {
        let p = settings_path();
        fs::create_dir_all(p.parent().unwrap())?;
        let text = format!(
            "default_dir={}\nopen_after_extract={}\nshow_after_compress={}\nmode={:?}\nconflict={:?}\n",
            self.default_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default(),
            self.open_after_extract as u8,
            self.show_after_compress as u8,
            self.mode,
            self.conflict
        );
        fs::write(&p, text).with_context(|| format!("cannot save {}", p.display()))
    }
}

// ---------------------------------------------------------------- multi-select gathering

/// Explorer runs the verb once per selected file. The first process becomes the leader,
/// waits until the others have added their paths, and handles all of them.
pub fn gather(action: &str, paths: &[PathBuf]) -> Result<Option<Vec<PathBuf>>> {
    if paths.len() != 1 {
        return Ok(Some(paths.to_vec()));
    }
    let dir = std::env::temp_dir().join(APP);
    fs::create_dir_all(&dir)?;
    let spool = dir.join(format!("{action}.list"));
    let lock = dir.join(format!("{action}.lock"));
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&spool)?;
        f.write_all(format!("{}\n", paths[0].display()).as_bytes())?;
    }
    for attempt in 0..2 {
        match fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(_) => {
                // leader: wait until nobody has added a path for 400 ms (at most 5 s)
                let start = Instant::now();
                let mut last = (0u64, Instant::now());
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    let len = fs::metadata(&spool).map(|m| m.len()).unwrap_or(0);
                    if len != last.0 {
                        last = (len, Instant::now());
                    } else if last.1.elapsed() > Duration::from_millis(400) || start.elapsed() > Duration::from_secs(5) {
                        break;
                    }
                }
                let text = fs::read_to_string(&spool).unwrap_or_default();
                let _ = fs::remove_file(&spool);
                let _ = fs::remove_file(&lock);
                let mut v: Vec<PathBuf> = Vec::new();
                for l in text.lines().filter(|l| !l.trim().is_empty()) {
                    let p = PathBuf::from(l.trim());
                    if !v.contains(&p) {
                        v.push(p);
                    }
                }
                return Ok(Some(v));
            }
            Err(_) => {
                // someone else leads; take over only a lock left behind by a crash
                let stale = fs::metadata(&lock)
                    .and_then(|m| m.modified())
                    .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > Duration::from_secs(15))
                    .unwrap_or(false);
                if stale && attempt == 0 {
                    let _ = fs::remove_file(&lock);
                    continue;
                }
                return Ok(None);
            }
        }
    }
    Ok(None)
}

pub fn default_archive_path(paths: &[PathBuf]) -> PathBuf {
    let first = &paths[0];
    let parent = first.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let name = if paths.len() == 1 {
        if first.is_dir() {
            file_name(first)
        } else {
            first.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".into())
        }
    } else {
        parent.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "archive".into())
    };
    let p = parent.join(format!("{name}.doz"));
    if p.exists() { free_name(&p) } else { p }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gather_collects_parallel_invocations_once() {
        // Explorer starts one process per selected file at almost the same moment
        let action = format!("test-{}", std::process::id());
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let a = action.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(i * 15));
                    gather(&a, &[PathBuf::from(format!("C:/files/f{i}.txt"))]).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let leaders: Vec<_> = results.iter().flatten().collect();
        assert_eq!(leaders.len(), 1, "exactly one process handles the selection");
        assert_eq!(leaders[0].len(), 8, "the leader sees every selected file");
    }

    #[test]
    fn settings_round_trip() {
        let dir = std::env::temp_dir().join(format!("doozip-settings-{}", std::process::id()));
        // SAFETY: tests in this module do not read APPDATA concurrently
        unsafe { std::env::set_var("APPDATA", &dir) };
        let s = Settings { default_dir: Some(PathBuf::from("D:/풀기")), open_after_extract: false, show_after_compress: true, mode: Preset::Max, conflict: Conflict::Rename };
        s.save().unwrap();
        let l = Settings::load();
        assert_eq!(l.default_dir, s.default_dir);
        assert_eq!((l.open_after_extract, l.show_after_compress, l.mode, l.conflict), (false, true, Preset::Max, Conflict::Rename));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn default_names() {
        let d = std::env::temp_dir().join(format!("doozip-names-{}", std::process::id()));
        fs::create_dir_all(d.join("사진")).unwrap();
        fs::write(d.join("보고서.hwp"), b"x").unwrap();
        assert_eq!(default_archive_path(&[d.join("사진")]), d.join("사진.doz"));
        assert_eq!(default_archive_path(&[d.join("보고서.hwp")]), d.join("보고서.doz"));
        fs::write(d.join("보고서.doz"), b"x").unwrap();
        assert_eq!(default_archive_path(&[d.join("보고서.hwp")]), d.join("보고서 (2).doz"));
        let _ = fs::remove_dir_all(d);
    }
}
