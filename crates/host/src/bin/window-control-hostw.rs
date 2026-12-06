#![windows_subsystem = "windows"]

fn main() {
    if let Err(err) = window_control_host::cli::run(true) {
        eprintln!("{err:#}");
        std::process::exit(1);
    }
}
