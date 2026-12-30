//! The part of the `dbus` crate `daemon_worker` uses, over melbad's pipe.
//!
//! Windows has no session bus. The daemon answers there with the same method,
//! property and error names (`melba_ipc::rpc`), so the worker imports this
//! module as `dbus` and stays one piece of code on both systems.

use melba_ipc::rpc::{self, Remote};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// An object path. The pipe carries it as the string it is.
#[derive(Serialize)]
pub struct Path(String);

impl From<String> for Path {
    fn from(path: String) -> Self {
        Self(path)
    }
}

#[derive(Debug)]
pub struct Error(rpc::Error);

impl Error {
    pub fn name(&self) -> Option<&str> {
        Some(&self.0.name)
    }
    pub fn message(&self) -> Option<&str> {
        Some(&self.0.message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value)
        .map_err(|e| Error(rpc::Error::new("InvalidSignature", e.to_string())))
}

pub mod arg {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    pub trait Arg {}
    impl<T: Serialize> Arg for T {}
    pub trait Append: Serialize {}
    impl<T: Serialize> Append for T {}
    /// A call's arguments: a tuple, or `()`.
    pub trait AppendAll: Serialize {}
    impl<T: Serialize> AppendAll for T {}

    #[derive(Debug, Deserialize)]
    pub struct Variant(pub Value);
    pub type PropMap = std::collections::HashMap<String, Variant>;

    pub trait RefArg {
        fn as_iter(&self) -> Option<std::slice::Iter<'_, Value>>;
    }
    impl RefArg for Value {
        fn as_iter(&self) -> Option<std::slice::Iter<'_, Value>> {
            self.as_array().map(|items| items.iter())
        }
    }
}

pub mod blocking {
    use super::{DeserializeOwned, Error, Remote, Serialize, Value, decode, rpc};
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::time::Duration;

    const BUS_ITSELF: &str = "org.freedesktop.DBus";

    pub struct Connection(());

    impl Connection {
        pub fn new_session() -> Result<Self, Error> {
            Ok(Self(()))
        }

        pub fn with_proxy(
            &self,
            destination: &str,
            _path: &str,
            timeout: Duration,
        ) -> Proxy<'_, &Connection> {
            Proxy {
                remote: Remote::new(timeout),
                bus: destination == BUS_ITSELF,
                snapshot: RefCell::new(None),
                connection: PhantomData,
            }
        }
    }

    /// The daemon, or the bus asked about the daemon.
    pub struct Proxy<'a, C> {
        remote: Remote,
        bus: bool,
        /// One request returns every property. A proxy reads them from the
        /// first answer it got, so what it reports belongs to one moment.
        snapshot: RefCell<Option<Value>>,
        connection: PhantomData<(&'a (), C)>,
    }

    impl<C> Proxy<'_, C> {
        pub fn method_call<R: DeserializeOwned, I, M, A: Serialize>(
            &self,
            _interface: I,
            method: M,
            args: A,
        ) -> Result<R, Error>
        where
            M: AsRef<str>,
        {
            let value = if self.bus {
                // A daemon that is there but slow still owns the name.
                let present = !matches!(self.remote.properties(),
                    Err(error) if error.name.ends_with(".ServiceUnknown"));
                match method.as_ref() {
                    "NameHasOwner" => Value::Bool(present),
                    _ if present => Value::String(rpc::service()),
                    _ => {
                        return Err(Error(rpc::Error::new(
                            "NameHasNoOwner",
                            "melbad is not running",
                        )));
                    }
                }
            } else {
                self.remote.call(method.as_ref(), args).map_err(Error)?
            };
            // One result is a one-element tuple to the caller, none is `()`.
            decode(match value {
                Value::Null => Value::Null,
                value => Value::Array(vec![value]),
            })
        }

        fn property(&self, name: &str) -> Result<Value, Error> {
            let mut snapshot = self.snapshot.borrow_mut();
            if snapshot.is_none() {
                *snapshot = Some(self.remote.properties().map_err(Error)?);
            }
            snapshot
                .as_mut()
                .and_then(|all| all.get(name))
                .cloned()
                .ok_or_else(|| Error(rpc::Error::new("UnknownProperty", name)))
        }
    }

    pub mod stdintf {
        pub mod org_freedesktop_dbus {
            use super::super::{DeserializeOwned, Error, Proxy, Serialize, decode};

            pub trait Properties {
                fn get<T: DeserializeOwned>(&self, interface: &str, name: &str)
                -> Result<T, Error>;
                fn set<T: Serialize>(
                    &self,
                    interface: &str,
                    name: &str,
                    value: T,
                ) -> Result<(), Error>;
            }

            impl<C> Properties for Proxy<'_, C> {
                fn get<T: DeserializeOwned>(&self, _: &str, name: &str) -> Result<T, Error> {
                    decode(self.property(name)?)
                }
                fn set<T: Serialize>(&self, _: &str, name: &str, value: T) -> Result<(), Error> {
                    self.remote.set(name, value).map_err(Error)
                }
            }
        }
    }
}

/// A pipe name for one test. The variable that carries it belongs to the whole
/// process, so tests that use it take turns.
#[cfg(test)]
pub(crate) fn private_service() -> (String, std::sync::MutexGuard<'static, ()>) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let service = format!(
        "melba-app-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    // SAFETY: on Windows the environment is guarded by the system's own lock.
    unsafe { std::env::set_var("MELBA_IPC_SERVICE", &service) };
    (service, turn)
}

#[cfg(test)]
mod tests {
    use super::arg::{PropMap, RefArg as _};
    use super::blocking::Connection;
    use super::blocking::stdintf::org_freedesktop_dbus::Properties as _;
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn the_worker_reads_and_calls_the_daemon_as_on_a_bus() {
        let (service, _turn) = private_service();
        let connection = Connection::new_session().unwrap();
        let timeout = Duration::from_millis(500);
        let bus = connection.with_proxy("org.freedesktop.DBus", "/", timeout);
        let owned = || bus.method_call::<(bool,), _, _, _>("", "NameHasOwner", ("x",));
        assert!(!owned().unwrap().0);
        assert!(
            bus.method_call::<(String,), _, _, _>("", "GetNameOwner", ("x",))
                .is_err()
        );

        let server = melba_ipc::Server::bind(&service).unwrap();
        std::thread::spawn(move || {
            rpc::serve(server, |request| match request {
                rpc::Request::Properties => Ok(json!({
                    "Position": 5_000_000_000i64,
                    "Metadata": { "melba:queue": ["a", "b"], "melba:idx": 1 },
                })),
                rpc::Request::Call { method, args } if method == "Echo" => Ok(args[0].clone()),
                rpc::Request::Call { method, .. } if method == "Quiet" => Ok(Value::Null),
                _ => Err(rpc::Error::invalid_args("no")),
            })
        });
        assert!(owned().unwrap().0);
        let proxy = connection.with_proxy("melba", "/", timeout);
        assert_eq!(proxy.get::<i64>("", "Position").unwrap(), 5_000_000_000);
        let metadata = proxy.get::<PropMap>("", "Metadata").unwrap();
        assert_eq!(metadata["melba:idx"].0.as_u64(), Some(1));
        let queue: Vec<_> = metadata["melba:queue"].0.as_iter().unwrap().collect();
        assert_eq!(queue, ["a", "b"]);
        let (echo,): (String,) = proxy.method_call("", "Echo", ("x",)).unwrap();
        assert_eq!(echo, "x");
        proxy.method_call::<(), _, _, _>("", "Quiet", ()).unwrap();
        let refused = proxy.set("", "Volume", 1.0).unwrap_err();
        assert_eq!(
            refused.name(),
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );
    }
}
