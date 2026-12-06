#![windows_subsystem = "windows"]

fn main() {
    if let Err(err) = window_control_client::cli::run(true) {
        eprintln!("{err:#}");
        std::process::exit(1);
    }
}
