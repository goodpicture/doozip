//! Windows desktop side: Explorer right-click menu, progress window and dialogs.
//!
//! The menu runs `doozip.exe gui <action> "<file>"`. Explorer starts one process per selected
//! file, so `gather` lets the first process collect the others' files and handle them together.

use crate::desktop::{CONFLICTS, MODES, SPLITS, Settings, default_archive_path, file_name, gather};
use crate::{
    AskFn, CANCELLED, Conflict, CreateOpts, Decision, Dest, ExtractOpts, NEED_PASSWORD, Preset, Progress, TuneArgs,
    WRONG_PASSWORD, archive_names, create, extract_any, formats, target_dir,
};
use anyhow::{Context, Result, anyhow, bail};
use native_windows_gui as nwg;
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const APP: &str = crate::desktop::APP;

// ---------------------------------------------------------------- entry

pub fn run(action: &str, paths: &[PathBuf]) -> Result<()> {
    nwg::init().map_err(|e| anyhow!("{e}"))?;
    #[allow(deprecated)]
    unsafe {
        nwg::set_dpi_awareness()
    };
    let _ = nwg::Font::set_global_family("Malgun Gothic");
    let settings = Settings::load();
    let paths: Vec<PathBuf> = match action {
        "settings" | "drop" | "home" => paths.to_vec(),
        _ => match gather(action, paths)? {
            Some(p) => p,
            None => return Ok(()), // another process handles this selection
        },
    };
    let res = match action {
        "compress" => compress_gui(&paths, false, &settings),
        "compress-opts" => compress_gui(&paths, true, &settings),
        "x-smart" => each_archive(&paths, |a| extract_gui(a, Where::Next(Dest::Smart), &settings)),
        "x-here" => each_archive(&paths, |a| extract_gui(a, Where::Next(Dest::Here), &settings)),
        "x-folder" => each_archive(&paths, |a| extract_gui(a, Where::Next(Dest::Folder), &settings)),
        "x-default" => {
            let dir = match &settings.default_dir {
                Some(d) => d.clone(),
                None => match pick_folder("기본으로 풀 폴더를 고르세요")? {
                    Some(d) => {
                        let mut s = settings.clone();
                        s.default_dir = Some(d.clone());
                        s.save()?;
                        d
                    }
                    None => return Ok(()),
                },
            };
            each_archive(&paths, |a| extract_gui(a, Where::Base(dir.clone(), Dest::Folder), &settings))
        }
        "x-choose" => match pick_folder("풀 폴더를 고르세요")? {
            Some(d) => each_archive(&paths, |a| extract_gui(a, Where::Base(d.clone(), Dest::Smart), &settings)),
            None => Ok(()),
        },
        "test" => test_gui(&paths),
        "open" => match paths.first() {
            Some(p) => viewer(p, &settings),
            None => Ok(()),
        },
        "drop" => {
            let all_archives = !paths.is_empty() && paths.iter().all(|p| p.is_file() && formats::detect(p).is_ok());
            if all_archives {
                each_archive(&paths, |a| extract_gui(a, Where::Next(Dest::Smart), &settings))
            } else {
                compress_gui(&paths, true, &settings)
            }
        }
        "settings" => settings_dialog(),
        "home" => home(),
        a => bail!("unknown action {a}"),
    };
    match res {
        Err(e) if e.to_string() == CANCELLED => Ok(()),
        r => r,
    }
}

fn each_archive(paths: &[PathBuf], mut f: impl FnMut(&Path) -> Result<()>) -> Result<()> {
    let mut errors = Vec::new();
    for p in paths {
        match f(p) {
            Ok(()) => {}
            Err(e) if e.to_string() == CANCELLED => return Ok(()),
            Err(e) => errors.push(format!("{}: {}", file_name(p), korean_error(&e))),
        }
    }
    if !errors.is_empty() {
        error_box(&errors.join("\n"));
    }
    Ok(())
}

fn korean_error(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    if s.contains(WRONG_PASSWORD) {
        "암호가 틀렸거나 압축 파일이 손상되었습니다.".into()
    } else if s.contains("not a Doozip archive") || s.starts_with("unknown archive format") {
        "지원하지 않는 형식이거나 압축 파일이 아닙니다.".into()
    } else if s.contains("footer missing") {
        "압축 파일이 잘렸거나 손상되었습니다. 분할 압축이면 빠진 조각이 없는지 확인하세요.".into()
    } else if s.contains("checksum mismatch") || s.contains("is damaged") {
        format!("압축 파일이 손상되었습니다. ({s})")
    } else {
        s
    }
}

pub fn error_box(msg: &str) {
    let _ = nwg::init();
    nwg::error_message(APP, msg);
}

fn info_box(msg: &str) {
    nwg::simple_message(APP, msg);
}

// ---------------------------------------------------------------- progress window

struct ProgressUi {
    window: nwg::Window,
    status: nwg::Label,
    bar: nwg::ProgressBar,
    detail: nwg::Label,
    cancel: nwg::Button,
    timer: nwg::AnimationTimer,
}

fn fmt_bytes(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else {
        format!("{:.0} KB", f / 1e3)
    }
}

/// Runs `job` on a worker thread while a progress window with a Cancel button is shown.
fn with_progress<T: Send + 'static>(
    title: &str,
    prog: Arc<Progress>,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let result: Arc<Mutex<Option<Result<T>>>> = Arc::new(Mutex::new(None));
    let r2 = result.clone();
    let worker = std::thread::spawn(move || {
        let r = job();
        *r2.lock().unwrap() = Some(r);
    });

    let mut ui = ProgressUi {
        window: Default::default(),
        status: Default::default(),
        bar: Default::default(),
        detail: Default::default(),
        cancel: Default::default(),
        timer: Default::default(),
    };
    let e = |e: nwg::NwgError| anyhow!("{e}");
    nwg::Window::builder()
        .size((480, 170))
        .center(true)
        .title(title)
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX | nwg::WindowFlags::VISIBLE)
        .build(&mut ui.window)
        .map_err(e)?;
    nwg::Label::builder().text("준비하는 중…").position((16, 14)).size((448, 22)).parent(&ui.window).build(&mut ui.status).map_err(e)?;
    nwg::ProgressBar::builder().range(0..1000).position((16, 42)).size((448, 22)).parent(&ui.window).build(&mut ui.bar).map_err(e)?;
    nwg::Label::builder().text("").position((16, 72)).size((448, 22)).parent(&ui.window).build(&mut ui.detail).map_err(e)?;
    nwg::Button::builder().text("취소").position((364, 104)).size((100, 30)).parent(&ui.window).build(&mut ui.cancel).map_err(e)?;
    nwg::AnimationTimer::builder()
        .parent(&ui.window)
        .interval(Duration::from_millis(100))
        .active(true)
        .build(&mut ui.timer)
        .map_err(e)?;
    let ui = Rc::new(ui);
    let start = Instant::now();
    let ui2 = ui.clone();
    let p2 = prog.clone();
    let res2 = result.clone();
    let handler = nwg::full_bind_event_handler(&ui.window.handle, move |evt, data, handle| match evt {
        nwg::Event::OnTimerTick => {
            if res2.lock().unwrap().is_some() {
                nwg::stop_thread_dispatch();
                return;
            }
            if p2.cancel.load(Relaxed) {
                return;
            }
            let done = p2.done.load(Relaxed);
            let total = p2.total.load(Relaxed).max(1);
            ui2.bar.set_pos(((done.min(total) as f64 / total as f64) * 1000.0) as u32);
            let cur = p2.current.lock().unwrap().clone();
            if !cur.is_empty() {
                ui2.status.set_text(&cur);
            }
            let el = start.elapsed().as_secs_f64().max(0.1);
            let speed = done as f64 / el;
            let left = if speed > 0.0 { ((total.saturating_sub(done)) as f64 / speed) as u64 } else { 0 };
            ui2.detail.set_text(&format!(
                "{} / {} · {}/s · 남은 시간 {}:{:02}",
                fmt_bytes(done),
                fmt_bytes(total),
                fmt_bytes(speed as u64),
                left / 60,
                left % 60
            ));
        }
        nwg::Event::OnButtonClick if handle == ui2.cancel.handle => {
            p2.cancel.store(true, Relaxed);
            ui2.status.set_text("취소하는 중…");
        }
        nwg::Event::OnWindowClose => {
            if let nwg::EventData::OnWindowClose(d) = &data {
                d.close(false);
            }
            p2.cancel.store(true, Relaxed);
            ui2.status.set_text("취소하는 중…");
        }
        _ => {}
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&handler);
    ui.window.set_visible(false);
    let _ = worker.join();
    let r = result.lock().unwrap().take();
    r.unwrap_or_else(|| Err(anyhow!("the job stopped unexpectedly")))
}

// ---------------------------------------------------------------- small dialogs

fn pick_folder(title: &str) -> Result<Option<PathBuf>> {
    let mut d = nwg::FileDialog::default();
    nwg::FileDialog::builder()
        .title(title)
        .action(nwg::FileDialogAction::OpenDirectory)
        .build(&mut d)
        .map_err(|e| anyhow!("{e}"))?;
    if d.run(None::<&nwg::Window>) {
        Ok(d.get_selected_item().ok().map(PathBuf::from))
    } else {
        Ok(None)
    }
}

fn pick_save(default: &Path) -> Result<Option<PathBuf>> {
    let mut d = nwg::FileDialog::default();
    let mut b = nwg::FileDialog::builder()
        .title("압축 파일 저장 위치")
        .action(nwg::FileDialogAction::Save)
        .filters("Doozip 압축 파일(*.doz)|모든 파일(*.*)");
    if let Some(p) = default.parent() {
        b = b.default_folder(p.display().to_string());
    }
    b.build(&mut d).map_err(|e| anyhow!("{e}"))?;
    if d.run(None::<&nwg::Window>) {
        Ok(d.get_selected_item().ok().map(|s| {
            let p = PathBuf::from(s);
            if p.extension().is_none() { p.with_extension("doz") } else { p }
        }))
    } else {
        Ok(None)
    }
}

/// Password prompt; None when the user cancels.
fn ask_password(archive_name: &str, wrong: bool) -> Result<Option<String>> {
    let e = |e: nwg::NwgError| anyhow!("{e}");
    let mut w = nwg::Window::default();
    let mut lab = nwg::Label::default();
    let mut input = nwg::TextInput::default();
    let mut ok = nwg::Button::default();
    let mut cancel = nwg::Button::default();
    nwg::Window::builder()
        .size((420, 150))
        .center(true)
        .title("암호 입력")
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
        .topmost(true)
        .build(&mut w)
        .map_err(e)?;
    let msg = if wrong { format!("암호가 틀렸습니다. '{archive_name}'의 암호를 다시 입력하세요.") } else { format!("'{archive_name}'의 암호를 입력하세요.") };
    nwg::Label::builder().text(&msg).position((16, 14)).size((388, 40)).parent(&w).build(&mut lab).map_err(e)?;
    nwg::TextInput::builder().password(Some('●')).position((16, 58)).size((388, 26)).focus(true).parent(&w).build(&mut input).map_err(e)?;
    nwg::Button::builder().text("확인").position((196, 98)).size((100, 30)).parent(&w).build(&mut ok).map_err(e)?;
    nwg::Button::builder().text("취소").position((304, 98)).size((100, 30)).parent(&w).build(&mut cancel).map_err(e)?;
    let out: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let (o2, okh, ch, ih) = (out.clone(), ok.handle, cancel.handle, input.handle);
    let input = Rc::new(input);
    let i2 = input.clone();
    let h = nwg::full_bind_event_handler(&w.handle, move |evt, _d, handle| match evt {
        nwg::Event::OnButtonClick if handle == okh => {
            *o2.borrow_mut() = Some(i2.text());
            nwg::stop_thread_dispatch();
        }
        nwg::Event::OnKeyEnter if handle == ih => {
            *o2.borrow_mut() = Some(i2.text());
            nwg::stop_thread_dispatch();
        }
        nwg::Event::OnButtonClick if handle == ch => nwg::stop_thread_dispatch(),
        nwg::Event::OnWindowClose => nwg::stop_thread_dispatch(),
        _ => {}
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&h);
    w.set_visible(false);
    let r = out.borrow().clone();
    Ok(r.filter(|s| !s.is_empty()))
}

/// Asked from the worker thread when a file already exists.
pub fn ask_conflict(dst: &Path) -> Decision {
    let run = || -> Result<Decision> {
        let e = |e: nwg::NwgError| anyhow!("{e}");
        let mut w = nwg::Window::default();
        let mut lab = nwg::Label::default();
        let mut all = nwg::CheckBox::default();
        let mut b_over = nwg::Button::default();
        let mut b_skip = nwg::Button::default();
        let mut b_ren = nwg::Button::default();
        let mut b_cancel = nwg::Button::default();
        nwg::Window::builder()
            .size((500, 170))
            .center(true)
            .title("같은 이름의 파일이 있습니다")
            .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
            .topmost(true)
            .build(&mut w)
            .map_err(e)?;
        let size = fs::metadata(dst).map(|m| fmt_bytes(m.len())).unwrap_or_default();
        let text = format!("이미 있는 파일: {}\n({size})", dst.display());
        nwg::Label::builder().text(&text).position((16, 12)).size((468, 52)).parent(&w).build(&mut lab).map_err(e)?;
        nwg::CheckBox::builder().text("남은 파일에도 모두 적용").position((16, 70)).size((300, 24)).parent(&w).build(&mut all).map_err(e)?;
        nwg::Button::builder().text("덮어쓰기").position((16, 110)).size((110, 32)).parent(&w).build(&mut b_over).map_err(e)?;
        nwg::Button::builder().text("건너뛰기").position((134, 110)).size((110, 32)).parent(&w).build(&mut b_skip).map_err(e)?;
        nwg::Button::builder().text("이름 바꾸기").position((252, 110)).size((110, 32)).parent(&w).build(&mut b_ren).map_err(e)?;
        nwg::Button::builder().text("취소").position((374, 110)).size((110, 32)).parent(&w).build(&mut b_cancel).map_err(e)?;
        let out = Rc::new(RefCell::new(Decision::Cancel));
        let o2 = out.clone();
        let all = Rc::new(all);
        let a2 = all.clone();
        let (ho, hs, hr, hc) = (b_over.handle, b_skip.handle, b_ren.handle, b_cancel.handle);
        let h = nwg::full_bind_event_handler(&w.handle, move |evt, _d, handle| {
            let every = a2.check_state() == nwg::CheckBoxState::Checked;
            let pick = match evt {
                nwg::Event::OnButtonClick if handle == ho => Some(if every { Decision::OverwriteAll } else { Decision::Overwrite }),
                nwg::Event::OnButtonClick if handle == hs => Some(if every { Decision::SkipAll } else { Decision::Skip }),
                nwg::Event::OnButtonClick if handle == hr => Some(if every { Decision::RenameAll } else { Decision::Rename }),
                nwg::Event::OnButtonClick if handle == hc => Some(Decision::Cancel),
                nwg::Event::OnWindowClose => Some(Decision::Cancel),
                _ => None,
            };
            if let Some(p) = pick {
                *o2.borrow_mut() = p;
                nwg::stop_thread_dispatch();
            }
        });
        nwg::dispatch_thread_events();
        nwg::unbind_event_handler(&h);
        w.set_visible(false);
        let d = *out.borrow();
        Ok(d)
    };
    run().unwrap_or(Decision::Cancel)
}

// ---------------------------------------------------------------- extract

#[derive(Clone)]
enum Where {
    /// next to the archive
    Next(Dest),
    /// into a chosen base folder
    Base(PathBuf, Dest),
}

fn extract_gui(archive: &Path, wh: Where, settings: &Settings) -> Result<()> {
    let (base, dest) = match wh {
        Where::Next(d) => (archive.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(".")), d),
        Where::Base(b, d) => (b, d),
    };
    let name = file_name(archive);
    let mut password: Option<String> = None;
    let mut wrong = false;
    loop {
        // listing needs the password for archives with encrypted names
        let names = match archive_names(archive, &password) {
            Ok(n) => n,
            Err(e) if e.to_string() == NEED_PASSWORD || e.to_string() == WRONG_PASSWORD => {
                wrong = e.to_string() == WRONG_PASSWORD;
                match ask_password(&name, wrong)? {
                    Some(p) => {
                        password = Some(p);
                        continue;
                    }
                    None => bail!(CANCELLED),
                }
            }
            Err(e) => return Err(e),
        };
        let out_dir = target_dir(archive, &base, dest, &names);
        let prog = Arc::new(Progress::default());
        let (a, pw, od, conflict, p2) = (archive.to_path_buf(), password.clone(), out_dir.clone(), settings.conflict, prog.clone());
        let res = with_progress(&format!("{name} 푸는 중 - {APP}"), prog, move || {
            let ask: AskFn = &ask_conflict;
            let opts = ExtractOpts {
                out_dir: od,
                tune: TuneArgs::default(),
                password: pw,
                write: true,
                conflict,
                ask: Some(ask),
                progress: p2,
                quiet: true,
            };
            extract_any(&a, &opts)
        });
        match res {
            Ok(r) => {
                if settings.open_after_extract {
                    open_folder(&r.out_dir);
                }
                return Ok(());
            }
            Err(e) if e.to_string() == NEED_PASSWORD || e.to_string() == WRONG_PASSWORD => {
                wrong = password.is_some() || wrong;
                match ask_password(&name, wrong)? {
                    Some(p) => password = Some(p),
                    None => bail!(CANCELLED),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn test_gui(paths: &[PathBuf]) -> Result<()> {
    let mut lines = Vec::new();
    for archive in paths {
        let name = file_name(archive);
        let mut password: Option<String> = None;
        let mut wrong = false;
        let line = loop {
            let prog = Arc::new(Progress::default());
            let (a, pw, p2) = (archive.clone(), password.clone(), prog.clone());
            let res = with_progress(&format!("{name} 검사 중 - {APP}"), prog, move || {
                let opts = ExtractOpts {
                    out_dir: PathBuf::from("."),
                    tune: TuneArgs::default(),
                    password: pw,
                    write: false,
                    conflict: Conflict::Overwrite,
                    ask: None,
                    progress: p2,
                    quiet: true,
                };
                extract_any(&a, &opts)
            });
            match res {
                Ok(r) => break format!("{name}: 이상 없음 (파일 {}개, {})", r.files, fmt_bytes(r.bytes)),
                Err(e) if e.to_string() == CANCELLED => return Ok(()),
                Err(e) if e.to_string() == NEED_PASSWORD || e.to_string() == WRONG_PASSWORD => {
                    wrong = password.is_some() || wrong;
                    match ask_password(&name, wrong)? {
                        Some(p) => password = Some(p),
                        None => return Ok(()),
                    }
                }
                Err(e) => break format!("{name}: 문제 있음 - {}", korean_error(&e)),
            }
        };
        lines.push(line);
    }
    info_box(&lines.join("\n"));
    Ok(())
}

fn open_folder(dir: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

fn show_in_explorer(file: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", file.display())).spawn();
}

// ---------------------------------------------------------------- compress

struct CompressChoice {
    out: PathBuf,
    preset: Preset,
    password: Option<String>,
    split: u64,
    dedup: bool,
}

fn compress_gui(paths: &[PathBuf], with_dialog: bool, settings: &Settings) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut choice = CompressChoice { out: default_archive_path(paths), preset: settings.mode, password: None, split: 0, dedup: true };
    if with_dialog {
        match compress_dialog(&choice)? {
            Some(c) => choice = c,
            None => return Ok(()),
        }
    }
    let prog = Arc::new(Progress::default());
    let (out, inputs, p2) = (choice.out.clone(), paths.to_vec(), prog.clone());
    let opts = CreateOpts {
        preset: choice.preset,
        level: None,
        tune: TuneArgs::default(),
        dry_run: false,
        block_mib: None,
        no_dedup: !choice.dedup,
        no_bcj: false,
        password: choice.password.clone(),
        split: choice.split,
        progress: p2,
        quiet: true,
    };
    let title = format!("{} 만드는 중 - {APP}", file_name(&choice.out));
    let parts = with_progress(&title, prog, move || create(&out, &inputs, &opts))?;
    if settings.show_after_compress {
        if let Some(first) = parts.first() {
            show_in_explorer(first);
        }
    }
    Ok(())
}

fn compress_dialog(init: &CompressChoice) -> Result<Option<CompressChoice>> {
    let e = |e: nwg::NwgError| anyhow!("{e}");
    let mut w = nwg::Window::default();
    let mut l_out = nwg::Label::default();
    let mut t_out = nwg::TextInput::default();
    let mut b_browse = nwg::Button::default();
    let mut l_mode = nwg::Label::default();
    let mut c_mode: nwg::ComboBox<String> = Default::default();
    let mut l_split = nwg::Label::default();
    let mut c_split: nwg::ComboBox<String> = Default::default();
    let mut l_pw = nwg::Label::default();
    let mut t_pw = nwg::TextInput::default();
    let mut l_pw2 = nwg::Label::default();
    let mut t_pw2 = nwg::TextInput::default();
    let mut c_dedup = nwg::CheckBox::default();
    let mut b_ok = nwg::Button::default();
    let mut b_cancel = nwg::Button::default();
    nwg::Window::builder()
        .size((560, 300))
        .center(true)
        .title("압축하기 - Doozip")
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
        .build(&mut w)
        .map_err(e)?;
    let lab = |l: &mut nwg::Label, t: &str, y: i32, w: &nwg::Window| {
        nwg::Label::builder().text(t).position((16, y + 4)).size((100, 22)).parent(w).build(l)
    };
    lab(&mut l_out, "압축 파일", 16, &w).map_err(e)?;
    nwg::TextInput::builder().text(&init.out.display().to_string()).position((120, 16)).size((316, 26)).parent(&w).build(&mut t_out).map_err(e)?;
    nwg::Button::builder().text("찾아보기…").position((444, 14)).size((100, 30)).parent(&w).build(&mut b_browse).map_err(e)?;
    lab(&mut l_mode, "압축 방식", 56, &w).map_err(e)?;
    let mode_idx = MODES.iter().position(|m| m.0 == init.preset).unwrap_or(1);
    nwg::ComboBox::builder()
        .collection(MODES.iter().map(|m| m.1.to_string()).collect())
        .selected_index(Some(mode_idx))
        .position((120, 56))
        .size((316, 26))
        .parent(&w)
        .build(&mut c_mode)
        .map_err(e)?;
    lab(&mut l_split, "분할 압축", 94, &w).map_err(e)?;
    nwg::ComboBox::builder()
        .collection(SPLITS.iter().map(|s| s.1.to_string()).collect())
        .selected_index(Some(0))
        .position((120, 94))
        .size((316, 26))
        .parent(&w)
        .build(&mut c_split)
        .map_err(e)?;
    lab(&mut l_pw, "암호", 132, &w).map_err(e)?;
    nwg::TextInput::builder().password(Some('●')).position((120, 132)).size((316, 26)).parent(&w).build(&mut t_pw).map_err(e)?;
    lab(&mut l_pw2, "암호 확인", 168, &w).map_err(e)?;
    nwg::TextInput::builder().password(Some('●')).position((120, 168)).size((316, 26)).parent(&w).build(&mut t_pw2).map_err(e)?;
    nwg::CheckBox::builder()
        .text("같은 내용은 한 번만 저장 (중복 제거)")
        .check_state(if init.dedup { nwg::CheckBoxState::Checked } else { nwg::CheckBoxState::Unchecked })
        .position((120, 204))
        .size((380, 24))
        .parent(&w)
        .build(&mut c_dedup)
        .map_err(e)?;
    nwg::Button::builder().text("압축").position((336, 248)).size((100, 32)).parent(&w).build(&mut b_ok).map_err(e)?;
    nwg::Button::builder().text("취소").position((444, 248)).size((100, 32)).parent(&w).build(&mut b_cancel).map_err(e)?;

    struct Ui {
        w: nwg::Window,
        t_out: nwg::TextInput,
        c_mode: nwg::ComboBox<String>,
        c_split: nwg::ComboBox<String>,
        t_pw: nwg::TextInput,
        t_pw2: nwg::TextInput,
        c_dedup: nwg::CheckBox,
    }
    let ui = Rc::new(Ui { w, t_out, c_mode, c_split, t_pw, t_pw2, c_dedup });
    let out: Rc<RefCell<Option<CompressChoice>>> = Rc::new(RefCell::new(None));
    let (u2, o2) = (ui.clone(), out.clone());
    let (hb, hok, hc) = (b_browse.handle, b_ok.handle, b_cancel.handle);
    let h = nwg::full_bind_event_handler(&ui.w.handle, move |evt, _d, handle| match evt {
        nwg::Event::OnButtonClick if handle == hb => {
            if let Ok(Some(p)) = pick_save(Path::new(&u2.t_out.text())) {
                u2.t_out.set_text(&p.display().to_string());
            }
        }
        nwg::Event::OnButtonClick if handle == hok => {
            let pw = u2.t_pw.text();
            if pw != u2.t_pw2.text() {
                nwg::modal_error_message(&u2.w, APP, "암호와 암호 확인이 다릅니다.");
                return;
            }
            let path = u2.t_out.text();
            if path.trim().is_empty() {
                nwg::modal_error_message(&u2.w, APP, "압축 파일 이름을 적어 주세요.");
                return;
            }
            let mut out = PathBuf::from(path.trim());
            if out.extension().is_none() {
                out.set_extension("doz");
            }
            *o2.borrow_mut() = Some(CompressChoice {
                out,
                preset: MODES[u2.c_mode.selection().unwrap_or(1)].0,
                password: if pw.is_empty() { None } else { Some(pw) },
                split: SPLITS[u2.c_split.selection().unwrap_or(0)].0,
                dedup: u2.c_dedup.check_state() == nwg::CheckBoxState::Checked,
            });
            nwg::stop_thread_dispatch();
        }
        nwg::Event::OnButtonClick if handle == hc => nwg::stop_thread_dispatch(),
        nwg::Event::OnWindowClose => nwg::stop_thread_dispatch(),
        _ => {}
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&h);
    ui.w.set_visible(false);
    let r = out.borrow_mut().take();
    if let Some(c) = &r {
        if c.out.exists() {
            let msg = format!("{}이(가) 이미 있습니다. 덮어쓸까요?", c.out.display());
            let p = nwg::MessageParams { title: APP, content: &msg, buttons: nwg::MessageButtons::YesNo, icons: nwg::MessageIcons::Question };
            if nwg::message(&p) != nwg::MessageChoice::Yes {
                return Ok(None);
            }
        }
    }
    Ok(r)
}

// ---------------------------------------------------------------- settings and viewer windows

fn settings_dialog() -> Result<()> {
    let s = Settings::load();
    let e = |e: nwg::NwgError| anyhow!("{e}");
    let mut w = nwg::Window::default();
    let (mut l1, mut l2, mut l3) = (nwg::Label::default(), nwg::Label::default(), nwg::Label::default());
    let mut t_dir = nwg::TextInput::default();
    let mut b_dir = nwg::Button::default();
    let mut c_mode: nwg::ComboBox<String> = Default::default();
    let mut c_conf: nwg::ComboBox<String> = Default::default();
    let mut k_open = nwg::CheckBox::default();
    let mut k_show = nwg::CheckBox::default();
    let mut b_ok = nwg::Button::default();
    let mut b_cancel = nwg::Button::default();
    nwg::Window::builder()
        .size((560, 280))
        .center(true)
        .title("설정 - Doozip")
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
        .build(&mut w)
        .map_err(e)?;
    nwg::Label::builder().text("기본 풀기 폴더").position((16, 20)).size((120, 22)).parent(&w).build(&mut l1).map_err(e)?;
    nwg::TextInput::builder()
        .text(&s.default_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default())
        .position((140, 16))
        .size((296, 26))
        .parent(&w)
        .build(&mut t_dir)
        .map_err(e)?;
    nwg::Button::builder().text("찾아보기…").position((444, 14)).size((100, 30)).parent(&w).build(&mut b_dir).map_err(e)?;
    nwg::Label::builder().text("기본 압축 방식").position((16, 60)).size((120, 22)).parent(&w).build(&mut l2).map_err(e)?;
    nwg::ComboBox::builder()
        .collection(MODES.iter().map(|m| m.1.to_string()).collect())
        .selected_index(MODES.iter().position(|m| m.0 == s.mode))
        .position((140, 56))
        .size((296, 26))
        .parent(&w)
        .build(&mut c_mode)
        .map_err(e)?;
    nwg::Label::builder().text("같은 이름의 파일").position((16, 100)).size((120, 22)).parent(&w).build(&mut l3).map_err(e)?;
    nwg::ComboBox::builder()
        .collection(CONFLICTS.iter().map(|c| c.1.to_string()).collect())
        .selected_index(CONFLICTS.iter().position(|c| c.0 == s.conflict))
        .position((140, 96))
        .size((296, 26))
        .parent(&w)
        .build(&mut c_conf)
        .map_err(e)?;
    let st = |b: bool| if b { nwg::CheckBoxState::Checked } else { nwg::CheckBoxState::Unchecked };
    nwg::CheckBox::builder().text("풀고 나서 폴더 열기").check_state(st(s.open_after_extract)).position((140, 136)).size((380, 24)).parent(&w).build(&mut k_open).map_err(e)?;
    nwg::CheckBox::builder().text("압축하고 나서 탐색기에서 보여 주기").check_state(st(s.show_after_compress)).position((140, 164)).size((380, 24)).parent(&w).build(&mut k_show).map_err(e)?;
    nwg::Button::builder().text("저장").position((336, 228)).size((100, 32)).parent(&w).build(&mut b_ok).map_err(e)?;
    nwg::Button::builder().text("취소").position((444, 228)).size((100, 32)).parent(&w).build(&mut b_cancel).map_err(e)?;
    struct Ui {
        w: nwg::Window,
        t_dir: nwg::TextInput,
        c_mode: nwg::ComboBox<String>,
        c_conf: nwg::ComboBox<String>,
        k_open: nwg::CheckBox,
        k_show: nwg::CheckBox,
    }
    let ui = Rc::new(Ui { w, t_dir, c_mode, c_conf, k_open, k_show });
    let u2 = ui.clone();
    let (hd, hok, hc) = (b_dir.handle, b_ok.handle, b_cancel.handle);
    let h = nwg::full_bind_event_handler(&ui.w.handle, move |evt, _d, handle| match evt {
        nwg::Event::OnButtonClick if handle == hd => {
            if let Ok(Some(d)) = pick_folder("기본으로 풀 폴더를 고르세요") {
                u2.t_dir.set_text(&d.display().to_string());
            }
        }
        nwg::Event::OnButtonClick if handle == hok => {
            let dir = u2.t_dir.text();
            let new = Settings {
                default_dir: if dir.trim().is_empty() { None } else { Some(PathBuf::from(dir.trim())) },
                open_after_extract: u2.k_open.check_state() == nwg::CheckBoxState::Checked,
                show_after_compress: u2.k_show.check_state() == nwg::CheckBoxState::Checked,
                mode: MODES[u2.c_mode.selection().unwrap_or(1)].0,
                conflict: CONFLICTS[u2.c_conf.selection().unwrap_or(0)].0,
            };
            if let Err(err) = new.save() {
                nwg::modal_error_message(&u2.w, APP, &format!("{err:#}"));
                return;
            }
            nwg::stop_thread_dispatch();
        }
        nwg::Event::OnButtonClick if handle == hc => nwg::stop_thread_dispatch(),
        nwg::Event::OnWindowClose => nwg::stop_thread_dispatch(),
        _ => {}
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&h);
    ui.w.set_visible(false);
    Ok(())
}

/// "Open": list the contents with buttons to extract or test.
fn viewer(archive: &Path, settings: &Settings) -> Result<()> {
    let name = file_name(archive);
    let mut password: Option<String> = None;
    let names = loop {
        match archive_names(archive, &password) {
            Ok(n) => break n,
            Err(e) if e.to_string() == NEED_PASSWORD || e.to_string() == WRONG_PASSWORD => {
                match ask_password(&name, e.to_string() == WRONG_PASSWORD)? {
                    Some(p) => password = Some(p),
                    None => return Ok(()),
                }
            }
            Err(e) => {
                error_box(&format!("{name}: {}", korean_error(&e)));
                return Ok(());
            }
        }
    };
    let e = |e: nwg::NwgError| anyhow!("{e}");
    let mut w = nwg::Window::default();
    let mut list: nwg::ListBox<String> = Default::default();
    let mut info = nwg::Label::default();
    let (mut b_smart, mut b_choose, mut b_test, mut b_close) =
        (nwg::Button::default(), nwg::Button::default(), nwg::Button::default(), nwg::Button::default());
    nwg::Window::builder()
        .size((640, 460))
        .center(true)
        .title(&format!("{name} - {APP}"))
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX | nwg::WindowFlags::VISIBLE)
        .build(&mut w)
        .map_err(e)?;
    let shown: Vec<String> = names.iter().take(20000).cloned().collect();
    nwg::ListBox::builder().collection(shown).position((12, 12)).size((616, 360)).parent(&w).build(&mut list).map_err(e)?;
    nwg::Label::builder()
        .text(&format!("항목 {}개{}", names.len(), if names.len() > 20000 { " (앞의 2만 개만 보여 줍니다)" } else { "" }))
        .position((12, 380))
        .size((616, 22))
        .parent(&w)
        .build(&mut info)
        .map_err(e)?;
    nwg::Button::builder().text("여기에 풀기").position((12, 412)).size((140, 34)).parent(&w).build(&mut b_smart).map_err(e)?;
    nwg::Button::builder().text("다른 폴더에 풀기…").position((160, 412)).size((150, 34)).parent(&w).build(&mut b_choose).map_err(e)?;
    nwg::Button::builder().text("검사").position((318, 412)).size((100, 34)).parent(&w).build(&mut b_test).map_err(e)?;
    nwg::Button::builder().text("닫기").position((528, 412)).size((100, 34)).parent(&w).build(&mut b_close).map_err(e)?;
    let action: Rc<RefCell<Option<&'static str>>> = Rc::new(RefCell::new(None));
    let a2 = action.clone();
    let (h1, h2, h3, h4) = (b_smart.handle, b_choose.handle, b_test.handle, b_close.handle);
    let h = nwg::full_bind_event_handler(&w.handle, move |evt, _d, handle| {
        let pick = match evt {
            nwg::Event::OnButtonClick if handle == h1 => Some("smart"),
            nwg::Event::OnButtonClick if handle == h2 => Some("choose"),
            nwg::Event::OnButtonClick if handle == h3 => Some("test"),
            nwg::Event::OnButtonClick if handle == h4 => Some("close"),
            nwg::Event::OnWindowClose => Some("close"),
            _ => None,
        };
        if let Some(p) = pick {
            *a2.borrow_mut() = Some(p);
            nwg::stop_thread_dispatch();
        }
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&h);
    w.set_visible(false);
    let chosen = *action.borrow();
    match chosen {
        Some("smart") => each_archive(&[archive.to_path_buf()], |a| extract_gui(a, Where::Next(Dest::Smart), settings)),
        Some("choose") => match pick_folder("풀 폴더를 고르세요")? {
            Some(d) => each_archive(&[archive.to_path_buf()], |a| extract_gui(a, Where::Base(d.clone(), Dest::Smart), settings)),
            None => Ok(()),
        },
        Some("test") => test_gui(&[archive.to_path_buf()]),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- first start

fn is_installed() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    RegKey::predef(HKEY_CURRENT_USER).open_subkey("Software\\Classes\\*\\shell\\Doozip").is_ok()
}

/// doozip.exe double-clicked: offer to register the menu, or show what can be done.
fn home() -> Result<()> {
    if !is_installed() {
        let p = nwg::MessageParams {
            title: APP,
            content: "Doozip을 탐색기 오른쪽 버튼 메뉴에 등록할까요?\n\n관리자 권한은 필요 없고, 언제든 설정 > 앱에서 제거할 수 있습니다.",
            buttons: nwg::MessageButtons::YesNo,
            icons: nwg::MessageIcons::Question,
        };
        if nwg::message(&p) == nwg::MessageChoice::Yes {
            return install(false);
        }
        return Ok(());
    }
    let e = |e: nwg::NwgError| anyhow!("{e}");
    let mut w = nwg::Window::default();
    let mut lab = nwg::Label::default();
    let (mut b_set, mut b_rm, mut b_close) = (nwg::Button::default(), nwg::Button::default(), nwg::Button::default());
    nwg::Window::builder()
        .size((440, 150))
        .center(true)
        .title(APP)
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::VISIBLE)
        .build(&mut w)
        .map_err(e)?;
    let text = format!(
        "Doozip {}이 탐색기 메뉴에 등록되어 있습니다.\n파일이나 폴더를 오른쪽 버튼으로 눌러 쓰세요.",
        env!("CARGO_PKG_VERSION")
    );
    nwg::Label::builder().text(&text).position((16, 14)).size((408, 52)).parent(&w).build(&mut lab).map_err(e)?;
    nwg::Button::builder().text("설정").position((16, 96)).size((120, 34)).parent(&w).build(&mut b_set).map_err(e)?;
    nwg::Button::builder().text("메뉴에서 제거").position((144, 96)).size((140, 34)).parent(&w).build(&mut b_rm).map_err(e)?;
    nwg::Button::builder().text("닫기").position((324, 96)).size((100, 34)).parent(&w).build(&mut b_close).map_err(e)?;
    let choice: Rc<RefCell<&'static str>> = Rc::new(RefCell::new("close"));
    let c2 = choice.clone();
    let (hs, hr, hc) = (b_set.handle, b_rm.handle, b_close.handle);
    let h = nwg::full_bind_event_handler(&w.handle, move |evt, _d, handle| {
        let pick = match evt {
            nwg::Event::OnButtonClick if handle == hs => Some("settings"),
            nwg::Event::OnButtonClick if handle == hr => Some("remove"),
            nwg::Event::OnButtonClick if handle == hc => Some("close"),
            nwg::Event::OnWindowClose => Some("close"),
            _ => None,
        };
        if let Some(p) = pick {
            *c2.borrow_mut() = p;
            nwg::stop_thread_dispatch();
        }
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&h);
    w.set_visible(false);
    let c = *choice.borrow();
    match c {
        "settings" => settings_dialog(),
        "remove" => uninstall(),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- install / uninstall

const ARCHIVE_EXTS: &[&str] = &[
    "doz", "duz", "zip", "7z", "rar", "alz", "egg", "tar", "tgz", "gz", "txz", "xz", "tzst", "zst", "bz2",
    "tbz", "tbz2", "001",
];

fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Programs").join(APP)
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHChangeNotify(event: i32, flags: u32, item1: *const std::ffi::c_void, item2: *const std::ffi::c_void);
}

/// Tell Explorer that file associations changed, so the menu updates without a restart.
fn notify_shell() {
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0;
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

fn set_verb(classes: &winreg::RegKey, key: &str, label: &str, command: &str, icon: &str) -> Result<()> {
    let (k, _) = classes.create_subkey(key)?;
    k.set_value("MUIVerb", &label.to_string())?;
    k.set_value("Icon", &icon.to_string())?;
    k.set_value("MultiSelectModel", &"Player".to_string())?;
    let (c, _) = k.create_subkey("command")?;
    c.set_value("", &command.to_string())?;
    Ok(())
}

fn set_menu(classes: &winreg::RegKey, key: &str, label: &str, icon: &str) -> Result<()> {
    let (k, _) = classes.create_subkey(key)?;
    k.set_value("MUIVerb", &label.to_string())?;
    k.set_value("Icon", &icon.to_string())?;
    k.set_value("SubCommands", &String::new())?;
    Ok(())
}

pub fn install(in_place: bool) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let me = std::env::current_exe()?;
    let my_dir = me.parent().ok_or_else(|| anyhow!("cannot find the program folder"))?.to_path_buf();
    let dir = if in_place { my_dir.clone() } else { install_dir() };
    if !in_place {
        fs::create_dir_all(&dir)?;
        let dst = dir.join("doozip.exe");
        if me != dst {
            fs::copy(&me, &dst).with_context(|| format!("cannot copy to {} (is Doozip running?)", dst.display()))?;
        }
    }
    let w = if in_place { me.clone() } else { dir.join("doozip.exe") };
    let wq = format!("\"{}\"", w.display());
    let icon = format!("{},0", w.display());
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (classes, _) = hkcu.create_subkey("Software\\Classes")?;

    // compress: any file and any folder
    for root in ["*", "Directory"] {
        let m = format!("{root}\\shell\\Doozip");
        set_menu(&classes, &m, "Doozip으로 압축", &icon)?;
        set_verb(&classes, &format!("{m}\\shell\\a_compress"), "바로 압축하기 (.doz)", &format!("{wq} gui compress \"%1\""), &icon)?;
        set_verb(&classes, &format!("{m}\\shell\\b_compress_opts"), "압축 옵션 고르기…", &format!("{wq} gui compress-opts \"%1\""), &icon)?;
    }
    // extract: archive types, without taking over their default program
    for ext in ARCHIVE_EXTS {
        let m = format!("SystemFileAssociations\\.{ext}\\shell\\DoozipExtract");
        set_menu(&classes, &m, "Doozip으로 풀기", &icon)?;
        let verbs = [
            ("a_smart", "여기에 풀기 (알아서)", "x-smart"),
            ("b_here", "여기에 바로 풀기", "x-here"),
            ("c_folder", "압축 파일 이름으로 폴더 만들어 풀기", "x-folder"),
            ("d_default", "기본 폴더에 풀기", "x-default"),
            ("e_choose", "다른 폴더에 풀기…", "x-choose"),
            ("f_test", "압축 파일 검사", "test"),
            ("g_open", "열어 보기", "open"),
        ];
        for (k, label, action) in verbs {
            set_verb(&classes, &format!("{m}\\shell\\{k}"), label, &format!("{wq} gui {action} \"%1\""), &icon)?;
        }
    }
    // .doz opens in Doozip
    let (dozk, _) = classes.create_subkey(".doz")?;
    let current: String = dozk.get_value("").unwrap_or_default();
    if current.is_empty() || current == "Doozip.Archive" {
        dozk.set_value("", &"Doozip.Archive".to_string())?;
    }
    let (prog, _) = classes.create_subkey("Doozip.Archive")?;
    prog.set_value("", &"Doozip 압축 파일".to_string())?;
    let (di, _) = prog.create_subkey("DefaultIcon")?;
    di.set_value("", &icon)?;
    let (oc, _) = prog.create_subkey("shell\\open\\command")?;
    oc.set_value("", &format!("{wq} gui open \"%1\""))?;
    // Settings > Apps lists it, with an uninstall button
    let (u, _) = hkcu.create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Doozip")?;
    u.set_value("DisplayName", &"Doozip".to_string())?;
    u.set_value("DisplayVersion", &env!("CARGO_PKG_VERSION").to_string())?;
    u.set_value("Publisher", &"Doozip".to_string())?;
    u.set_value("DisplayIcon", &icon)?;
    u.set_value("InstallLocation", &dir.display().to_string())?;
    u.set_value("UninstallString", &format!("\"{}\" --uninstall", w.display()))?;
    u.set_value("NoModify", &1u32)?;
    u.set_value("NoRepair", &1u32)?;
    notify_shell();
    let msg = format!(
        "Doozip을 설치했습니다.\n\n위치: {}\n탐색기에서 파일이나 폴더를 오른쪽 버튼으로 누르면 'Doozip으로 압축', 압축 파일에는 'Doozip으로 풀기'가 나옵니다.\nWindows 11에서는 '더 많은 옵션 표시'(Shift+F10) 안에 있습니다.",
        dir.display()
    );
    println!("{msg}");
    let _ = nwg::init();
    nwg::simple_message(APP, &msg);
    Ok(())
}

pub fn uninstall() -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let classes = hkcu.open_subkey_with_flags("Software\\Classes", winreg::enums::KEY_ALL_ACCESS)?;
    let mut keys: Vec<String> = vec!["*\\shell\\Doozip".into(), "Directory\\shell\\Doozip".into(), "Doozip.Archive".into()];
    for ext in ARCHIVE_EXTS {
        keys.push(format!("SystemFileAssociations\\.{ext}\\shell\\DoozipExtract"));
    }
    for k in &keys {
        let _ = classes.delete_subkey_all(k);
    }
    if let Ok(dozk) = classes.open_subkey_with_flags(".doz", winreg::enums::KEY_ALL_ACCESS) {
        let v: String = dozk.get_value("").unwrap_or_default();
        if v == "Doozip.Archive" {
            drop(dozk);
            let _ = classes.delete_subkey_all(".doz");
        }
    }
    let _ = hkcu.delete_subkey_all("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Doozip");
    notify_shell();
    // remove the installed copy once this process has exited
    let dir = install_dir();
    let me = std::env::current_exe().unwrap_or_default();
    if dir.exists() {
        if me.starts_with(&dir) {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = format!("ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display());
            let _ = std::process::Command::new("cmd.exe").raw_arg(format!("/c {script}")).creation_flags(CREATE_NO_WINDOW).spawn();
        } else {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    let msg = "Doozip을 제거했습니다. 탐색기 메뉴에서 빠졌고 설치한 파일도 지웁니다.\n설정 파일(%APPDATA%\\Doozip)은 남겨 두었습니다.";
    println!("{msg}");
    let _ = nwg::init();
    nwg::simple_message(APP, msg);
    Ok(())
}
