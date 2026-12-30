//! The daemon's methods and properties as JSON messages.
//!
//! Names, argument order and units are those of the MPRIS interface the daemon
//! offers on Linux, and errors keep the bus's error names, so a frontend's
//! handling of them does not depend on the system it runs on.
use crate::{Client, Server};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

/// The name a daemon owns. `MELBA_IPC_SERVICE` selects another one, which is how
/// a test runs its own daemon beside the user's.
pub fn service() -> String {
    std::env::var("MELBA_IPC_SERVICE")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "org.mpris.MediaPlayer2.melba".into())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// `args` is an array, or null for a method without arguments.
    Call {
        method: String,
        args: Value,
    },
    /// Every property, as one consistent object.
    Properties,
    Set {
        property: String,
        value: Value,
    },
}

/// Why a request failed. `name` is a D-Bus error name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub name: String,
    pub message: String,
}

impl Error {
    pub fn new(name: &str, message: impl Into<String>) -> Self {
        Self {
            name: format!("org.freedesktop.DBus.Error.{name}"),
            message: message.into(),
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("Failed", message)
    }
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new("InvalidArgs", message)
    }

    fn from_io(error: &io::Error) -> Self {
        let name = match error.kind() {
            io::ErrorKind::NotFound => "ServiceUnknown",
            io::ErrorKind::TimedOut => "NoReply",
            io::ErrorKind::PermissionDenied => "AccessDenied",
            _ => "Disconnected",
        };
        Self::new(name, error.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.name, self.message)
    }
}

impl std::error::Error for Error {}

/// Answer requests on `server` with `handler`. Never returns.
pub fn serve(
    server: Server,
    handler: impl Fn(Request) -> Result<Value, Error> + Send + Sync + 'static,
) {
    server.serve(move |bytes| {
        let reply = serde_json::from_slice(bytes)
            .map_err(|e| Error::invalid_args(e.to_string()))
            .and_then(&handler);
        serde_json::to_vec(&reply).unwrap_or_default()
    });
}

/// A frontend's view of the daemon. It connects on first use and again after
/// the daemon restarts, so one value lasts as long as the frontend.
pub struct Remote {
    service: String,
    timeout: Duration,
    client: Mutex<Option<Client>>,
}

impl Remote {
    pub fn new(timeout: Duration) -> Self {
        Self::to(service(), timeout)
    }

    pub fn to(service: String, timeout: Duration) -> Self {
        Self {
            service,
            timeout,
            client: Mutex::new(None),
        }
    }

    pub fn call(&self, method: &str, args: impl Serialize) -> Result<Value, Error> {
        let args = serde_json::to_value(args).map_err(|e| Error::invalid_args(e.to_string()))?;
        self.request(&Request::Call {
            method: method.into(),
            args,
        })
    }

    pub fn properties(&self) -> Result<Value, Error> {
        self.request(&Request::Properties)
    }

    pub fn set(&self, property: &str, value: impl Serialize) -> Result<(), Error> {
        let value = serde_json::to_value(value).map_err(|e| Error::invalid_args(e.to_string()))?;
        self.request(&Request::Set {
            property: property.into(),
            value,
        })
        .map(|_| ())
    }

    fn request(&self, request: &Request) -> Result<Value, Error> {
        let bytes = serde_json::to_vec(request).map_err(|e| Error::failed(e.to_string()))?;
        let mut held = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let reused = held.is_some();
        let reply = self.send(&mut held, &bytes).or_else(|error| {
            // The daemon this connection led to is gone; ask its successor,
            // if there is one. A timeout is not that: it may still be working
            // on the request, which must not be carried out twice.
            if reused && error.kind() != io::ErrorKind::TimedOut {
                self.send(&mut held, &bytes)
            } else {
                Err(error)
            }
        });
        let reply = reply.map_err(|e| Error::from_io(&e))?;
        serde_json::from_slice::<Result<Value, Error>>(&reply)
            .map_err(|e| Error::failed(e.to_string()))?
    }

    fn send(&self, held: &mut Option<Client>, bytes: &[u8]) -> io::Result<Vec<u8>> {
        let mut client = match held.take() {
            Some(client) => client,
            None => Client::connect(&self.service, self.timeout)?,
        };
        let reply = client.call(bytes)?;
        *held = Some(client);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique(case: &str) -> String {
        format!("melba-rpc-test-{}-{case}", std::process::id())
    }

    #[test]
    fn arguments_and_errors_arrive_as_sent() {
        let name = unique("typed");
        let server = Server::bind(&name).unwrap();
        std::thread::spawn(move || {
            serve(server, |request| match request {
                Request::Call { method, args } if method == "Echo" => Ok(args),
                Request::Call { .. } => Err(Error::new("UnknownMethod", "no such method")),
                Request::Properties => Ok(serde_json::json!({"Volume": 0.5})),
                Request::Set { value, .. } => Ok(value),
            });
        });
        let remote = Remote::to(name, Duration::from_secs(5));
        assert_eq!(
            remote.call("Echo", (vec!["stream:1"], 2u32, true)).unwrap(),
            serde_json::json!([["stream:1"], 2, true])
        );
        assert_eq!(remote.call("Echo", ()).unwrap(), Value::Null);
        assert_eq!(
            remote.call("Nope", ()).unwrap_err().name,
            "org.freedesktop.DBus.Error.UnknownMethod"
        );
        assert_eq!(remote.properties().unwrap()["Volume"], 0.5);
        remote.set("Volume", 1.0).unwrap();
    }

    #[test]
    fn without_a_daemon_the_service_is_unknown() {
        let remote = Remote::to(unique("absent"), Duration::from_secs(1));
        assert_eq!(
            remote.properties().unwrap_err().name,
            "org.freedesktop.DBus.Error.ServiceUnknown"
        );
    }
}
