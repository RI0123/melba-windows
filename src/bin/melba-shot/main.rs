//! Development tool: capture the active KWin window. Linux only; elsewhere it
//! builds as a stub so that the workspace does.
#[cfg(not(windows))]
mod kwin;

#[cfg(not(windows))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    kwin::main()
}

#[cfg(windows)]
fn main() {
    eprintln!("melba-shot captures KWin windows and runs on Linux only");
    std::process::exit(1);
}
