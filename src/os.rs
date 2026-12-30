//! The few places where private files, links and shell commands differ between
//! systems.
use std::fs::OpenOptions;
use std::path::Path;
use std::process::Command;

/// Create the file readable by its owner only. Windows files inherit the
/// profile directory's access list, which already grants only the user.
#[cfg(unix)]
pub fn owner_only(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600)
}
#[cfg(windows)]
pub fn owner_only(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

/// Open the named file itself, never what a link there points at, and never
/// wait for a pipe. Callers still check `is_file`.
#[cfg(unix)]
pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
}
#[cfg(windows)]
pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
}

/// Create `path` for this user alone; refuse a link in its place.
#[cfg(unix)]
pub fn private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| e.to_string())?;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .and_then(|dir| dir.set_permissions(std::fs::Permissions::from_mode(0o700)))
        .map_err(|e| e.to_string())
}
#[cfg(windows)]
pub fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
    let found = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if found.is_dir() && !found.file_type().is_symlink() {
        Ok(())
    } else {
        Err(format!("{} is not a directory", path.display()))
    }
}

/// Show an `https://` page in the user's browser.
pub fn open_in_browser(url: &'static str) {
    #[cfg(unix)]
    let mut command = Command::new("xdg-open");
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    let _ = command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// `line` as the user's shell would run it.
#[cfg(unix)]
pub fn shell(line: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(line);
    command
}
#[cfg(windows)]
pub fn shell(line: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new("cmd.exe");
    // cmd does not read Rust's argument quoting; /S strips exactly these quotes.
    command
        .args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{line}\""));
    no_window(&mut command);
    command
}

/// A background process must not flash a console window over the desktop.
#[cfg(windows)]
pub fn no_window(command: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW)
}
#[cfg(unix)]
pub fn no_window(command: &mut Command) -> &mut Command {
    command
}
