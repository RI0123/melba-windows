//! melbad library — modules shared by the `melbad` daemon and its tools.

// The player drives its output through a handful of ALSA calls. On Windows
// the same calls are answered by WASAPI, under the same name.
#[cfg(windows)]
extern crate melba_wasapi as alsa;

pub mod audio;
pub mod auth;
#[cfg_attr(windows, path = "auth_gui/windows.rs")]
pub mod auth_gui;
#[cfg_attr(windows, path = "auth_webview/windows.rs")]
pub mod auth_webview;
pub mod config;
pub mod diag;
pub mod frontend;
pub mod library;
pub mod musickit;
pub mod os;
pub mod pipewire;
pub mod player;
pub mod remote;
#[cfg_attr(windows, path = "source_io/windows.rs")]
mod source_io;
pub mod stream;
#[cfg(windows)]
pub mod webview;
#[cfg_attr(windows, path = "wrapper/absent.rs")]
pub mod wrapper;
