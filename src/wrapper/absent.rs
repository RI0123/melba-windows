//! The managed decrypt service is a Linux program. On Windows it is never
//! installed, and the commands that would set it up say so.
use std::path::{Path, PathBuf};

const UNAVAILABLE: &str = "the managed ALAC service is not available on Windows";

pub fn installed() -> Option<PathBuf> {
    None
}

pub fn managed() -> bool {
    false
}

pub fn key_url() -> String {
    String::new()
}

pub fn check_wrapper(_url: &str) -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

pub fn status() -> String {
    UNAVAILABLE.into()
}

pub fn try_ready() -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

pub fn ensure() -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

/// Nothing runs, so nothing has to stop.
pub fn stop() -> Result<(), String> {
    Ok(())
}

pub fn read_login_password(_user: &str) -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

pub fn login(_user: &str, _pass: &str) -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

pub fn setup(_apk: Option<&Path>) -> Result<String, String> {
    Err(UNAVAILABLE.into())
}
