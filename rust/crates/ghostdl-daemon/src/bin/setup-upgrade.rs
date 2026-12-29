#![windows_subsystem = "windows"]

#[path = "setup/process.rs"]
mod process;

fn main() {
    let Some(root) = std::env::args_os().nth(1) else {
        std::process::exit(2);
    };
    if let Err(reason) = process::stop(std::path::Path::new(&root)) {
        eprintln!("{reason}");
        std::process::exit(1);
    }
}
