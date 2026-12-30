//! A command-line client's connection to the running daemon: the session bus
//! on Linux, the per-user pipe on Windows. Method names and arguments are the
//! same on both.
use std::time::Duration;

#[cfg(not(windows))]
pub use bus::Remote;
#[cfg(windows)]
pub use pipe::Remote;

#[cfg(not(windows))]
mod bus {
    use super::Duration;
    use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
    use dbus::blocking::{Connection, Proxy};

    const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

    pub struct Remote {
        conn: Connection,
        timeout: Duration,
    }

    impl Remote {
        pub fn connect(timeout: Duration) -> Result<Self, String> {
            let conn = Connection::new_session().map_err(|e| format!("dbus: {e}"))?;
            Ok(Self { conn, timeout })
        }

        fn proxy(&self) -> Proxy<'_, &Connection> {
            self.conn.with_proxy(
                "org.mpris.MediaPlayer2.melba",
                "/org/mpris/MediaPlayer2",
                self.timeout,
            )
        }

        pub fn call(&self, method: &str, args: impl dbus::arg::AppendAll) -> Result<(), String> {
            self.proxy()
                .method_call::<(), _, _, _>(PLAYER, method, args)
                .map_err(|e| e.to_string())
        }

        pub fn quit(&self) -> Result<(), String> {
            self.proxy()
                .method_call::<(), _, _, _>("org.mpris.MediaPlayer2", "Quit", ())
                .map_err(|e| e.to_string())
        }

        pub fn status(&self) -> Result<String, String> {
            self.proxy()
                .get(PLAYER, "PlaybackStatus")
                .map_err(|e| e.to_string())
        }

        pub fn set(
            &self,
            property: &str,
            value: impl dbus::arg::Arg + dbus::arg::Append,
        ) -> Result<(), String> {
            self.proxy()
                .set(PLAYER, property, value)
                .map_err(|e| e.to_string())
        }

        /// Seek the current track. The daemon ignores a stale track id per the
        /// specification, so this names the real one.
        pub fn set_position(&self, us: i64) -> Result<(), String> {
            let meta: dbus::arg::PropMap = self
                .proxy()
                .get(PLAYER, "Metadata")
                .map_err(|e| e.to_string())?;
            let track = meta
                .get("mpris:trackid")
                .and_then(|v| dbus::arg::cast::<dbus::Path>(&*v.0))
                .cloned()
                .ok_or("no mpris:trackid in Metadata")?;
            self.call("SetPosition", (track, us))
        }
    }
}

#[cfg(windows)]
mod pipe {
    use super::Duration;
    use melba_ipc::rpc;
    use serde::Serialize;
    use serde_json::Value;

    pub struct Remote(rpc::Remote);

    impl Remote {
        pub fn connect(timeout: Duration) -> Result<Self, String> {
            Ok(Self(rpc::Remote::new(timeout)))
        }

        pub fn call(&self, method: &str, args: impl Serialize) -> Result<(), String> {
            self.0
                .call(method, args)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }

        pub fn quit(&self) -> Result<(), String> {
            self.call("Quit", ())
        }

        pub fn properties(&self) -> Result<Value, String> {
            self.0.properties().map_err(|e| e.to_string())
        }

        pub fn status(&self) -> Result<String, String> {
            Ok(self.properties()?["PlaybackStatus"]
                .as_str()
                .unwrap_or_default()
                .to_owned())
        }

        pub fn set(&self, property: &str, value: impl Serialize) -> Result<(), String> {
            self.0.set(property, value).map_err(|e| e.to_string())
        }

        /// Seek the current track; see the bus version.
        pub fn set_position(&self, us: i64) -> Result<(), String> {
            let properties = self.properties()?;
            let track = properties["Metadata"]["mpris:trackid"]
                .as_str()
                .ok_or("no mpris:trackid in Metadata")?;
            self.call("SetPosition", (track, us))
        }
    }
}
