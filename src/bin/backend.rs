//! Headless Linux backend binary. Built inside WSL2 with:
//!   cargo build --release --no-default-features --features backend --bin alpine-launcher-backend

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Err(e) = alpine_launcher::backend::main_with_args(&args) {
        eprintln!("FAILED: {e:#}");
        std::process::exit(1);
    }
}
