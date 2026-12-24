//! doozip.exe: one program for the command line and the Explorer menu.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    if let Err(e) = doozip::cli_main() {
        doozip::report_error(&e);
        std::process::exit(1);
    }
}
