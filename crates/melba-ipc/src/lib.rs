//! Requests between `melbad` and its frontends on Windows.
//!
//! Linux uses the session bus for this. The bus also gives Melba two things a
//! bare pipe does not, so they are provided here:
//! * One owner per name: only the first `Server::bind` succeeds, which is what
//!   makes the daemon a single instance.
//! * One user per bus: the pipe is named after the user, its access list admits
//!   only that user, and a client refuses a pipe someone else created.
//!
//! A message is a little-endian `u32` length and that many bytes. A connection
//! carries any number of request/reply pairs, one at a time.
#![cfg(windows)]

pub mod rpc;

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Larger than any queue snapshot; a length beyond it is a broken peer.
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const BUFFER: u32 = 64 * 1024;
/// How long the server lets a client take to collect its reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Memory a Win32 call allocated for the caller with LocalAlloc.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from an API documented to use LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

/// `S-1-5-…` for a SID.
///
/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    if ConvertSidToStringSidW(sid, &mut text) == 0 {
        return Err(io::Error::last_os_error());
    }
    let _owned = Local(text.cast());
    let mut length = 0;
    while *text.add(length) != 0 {
        length += 1;
    }
    String::from_utf16(std::slice::from_raw_parts(text, length))
        .map_err(|_| io::Error::other("SID is not text"))
}

fn current_user() -> io::Result<String> {
    // SAFETY: the token handle is owned, and the buffer is as large as the
    // first call asked for and aligned for TOKEN_USER by its u64 elements.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut size = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        let capacity = (buffer.len() * 8) as u32;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            capacity,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_string((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

fn pipe_name(service: &str, user: &str) -> Vec<u16> {
    wide(&format!(r"\\.\pipe\{service}-{user}"))
}

/// One end of a connected pipe. All I/O is overlapped so it can be given up.
struct Pipe {
    handle: OwnedHandle,
    event: OwnedHandle,
}

impl Pipe {
    fn new(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: an unnamed manual-reset event, owned from here on.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            // SAFETY: checked above, and owned by nobody else.
            event: unsafe { OwnedHandle::from_raw_handle(event) },
        })
    }

    /// Run one overlapped call to completion or `deadline`; returns the bytes
    /// moved. The operation is always finished or cancelled on return, so the
    /// kernel never keeps a pointer to the caller's buffer.
    fn overlapped(
        &self,
        deadline: Option<Instant>,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<u32> {
        let handle = self.handle.as_raw_handle();
        // SAFETY: OVERLAPPED is plain data for which zero is the initial state.
        let mut state: OVERLAPPED = unsafe { std::mem::zeroed() };
        state.hEvent = self.event.as_raw_handle();
        let started = start(handle, &mut state);
        let mut timed_out = false;
        if started == 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_PIPE_CONNECTED) => return Ok(0),
                Some(ERROR_IO_PENDING) => {}
                _ => return Err(error),
            }
            let wait = deadline.map_or(INFINITE, |at| {
                at.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(INFINITE - 1)) as u32
            });
            // SAFETY: the event and the pipe outlive the wait.
            unsafe {
                if WaitForSingleObject(state.hEvent, wait) != WAIT_OBJECT_0 {
                    timed_out = true;
                    CancelIoEx(handle, &state);
                }
            }
        }
        let mut moved = 0;
        // SAFETY: waits for the operation above, which is complete, cancelled
        // or completing, so `state` is no longer referenced afterwards.
        if unsafe { GetOverlappedResult(handle, &state, &mut moved, 1) } == 0 {
            return Err(if timed_out {
                io::ErrorKind::TimedOut.into()
            } else {
                io::Error::last_os_error()
            });
        }
        // It may have finished between the timeout and the cancellation.
        Ok(moved)
    }

    fn read_exact(&self, mut out: &mut [u8], deadline: Option<Instant>) -> io::Result<()> {
        while !out.is_empty() {
            let length = out.len().min(1 << 20) as u32;
            let data = out.as_mut_ptr();
            // SAFETY: `data` is valid for `length` bytes until overlapped()
            // returns, which is after the kernel is done with it.
            let read = self.overlapped(deadline, |handle, state| unsafe {
                ReadFile(handle, data, length, null_mut(), state)
            })?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            out = &mut out[read as usize..];
        }
        Ok(())
    }

    fn write_all(&self, mut data: &[u8], deadline: Option<Instant>) -> io::Result<()> {
        while !data.is_empty() {
            let length = data.len().min(1 << 20) as u32;
            let start = data.as_ptr();
            // SAFETY: as in read_exact, for reading.
            let written = self.overlapped(deadline, |handle, state| unsafe {
                WriteFile(handle, start, length, null_mut(), state)
            })?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    fn send(&self, message: &[u8], deadline: Option<Instant>) -> io::Result<()> {
        if message.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "message too large",
            ));
        }
        let mut framed = Vec::with_capacity(4 + message.len());
        framed.extend_from_slice(&(message.len() as u32).to_le_bytes());
        framed.extend_from_slice(message);
        self.write_all(&framed, deadline)
    }

    fn receive(&self, deadline: Option<Instant>) -> io::Result<Vec<u8>> {
        let mut length = [0; 4];
        self.read_exact(&mut length, deadline)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message too large",
            ));
        }
        let mut message = vec![0; length];
        self.read_exact(&mut message, deadline)?;
        Ok(message)
    }
}

/// The one owner of a service name for this user.
pub struct Server {
    name: Vec<u16>,
    user: String,
    listening: Pipe,
}

impl Server {
    /// Claim `service`. `AddrInUse` means another process already has it.
    pub fn bind(service: &str) -> io::Result<Self> {
        let user = current_user()?;
        let name = pipe_name(service, &user);
        let listening = listen(&name, &user, true).map_err(|e| {
            // FILE_FLAG_FIRST_PIPE_INSTANCE reports an existing pipe this way.
            if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                io::Error::new(io::ErrorKind::AddrInUse, "already running")
            } else {
                e
            }
        })?;
        Ok(Self {
            name,
            user,
            listening,
        })
    }

    /// Answer requests until the process ends. Each connection has a thread, so
    /// a slow request holds up only the frontend that made it.
    pub fn serve(self, handler: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static) {
        let handler = Arc::new(handler);
        let Self {
            name,
            user,
            mut listening,
        } = self;
        loop {
            // SAFETY: a server handle, with the OVERLAPPED overlapped() keeps
            // alive until the call has finished.
            let connected = listening.overlapped(None, |handle, state| unsafe {
                ConnectNamedPipe(handle, state)
            });
            // The next instance exists before this one is let go, so the name
            // is never free for a second daemon to take.
            let next = loop {
                match listen(&name, &user, false) {
                    Ok(next) => break next,
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            };
            let pipe = std::mem::replace(&mut listening, next);
            if connected.is_err() {
                continue;
            }
            let handler = handler.clone();
            let _ = std::thread::Builder::new()
                .name("melba-ipc".into())
                .spawn(move || {
                    while let Ok(request) = pipe.receive(None) {
                        let reply = handler(&request);
                        if pipe
                            .send(&reply, Some(Instant::now() + REPLY_TIMEOUT))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
        }
    }
}

fn listen(name: &[u16], user: &str, first: bool) -> io::Result<Pipe> {
    // Owned by and open to this user alone, with nothing inherited.
    let sddl = wide(&format!("O:{user}D:P(A;;GA;;;{user})"));
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: NUL-terminated input; the result is released by `Local`, after
    // the pipe has copied it.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _owned = Local(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let mode = PIPE_ACCESS_DUPLEX
            | FILE_FLAG_OVERLAPPED
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        let handle = CreateNamedPipeW(
            name.as_ptr(),
            mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER,
            BUFFER,
            0,
            &attributes,
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Pipe::new(OwnedHandle::from_raw_handle(handle))
    }
}

/// A frontend's connection to the daemon.
pub struct Client {
    pipe: Pipe,
    timeout: Duration,
    /// A request that failed midway leaves the stream out of step.
    broken: bool,
}

impl Client {
    /// `NotFound` means no daemon is running. `timeout` also bounds each call.
    pub fn connect(service: &str, timeout: Duration) -> io::Result<Self> {
        let user = current_user()?;
        let name = pipe_name(service, &user);
        let deadline = Instant::now() + timeout;
        let handle = loop {
            // Identification only: whoever answers cannot act as this user.
            // SAFETY: NUL-terminated name; the handle is checked and owned.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                // SAFETY: a valid handle owned by nobody else.
                break unsafe { OwnedHandle::from_raw_handle(handle) };
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
                return Err(error);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // SAFETY: NUL-terminated name. Zero would mean the pipe's default.
            unsafe { WaitNamedPipeW(name.as_ptr(), left.as_millis().clamp(1, 1000) as u32) };
        };
        if owner(&handle)? != user {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the pipe belongs to another user",
            ));
        }
        Ok(Self {
            pipe: Pipe::new(handle)?,
            timeout,
            broken: false,
        })
    }

    /// Send one request and wait for its reply. After an error the connection
    /// is finished; connect again.
    pub fn call(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        if self.broken {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let deadline = Some(Instant::now() + self.timeout);
        let reply = self
            .pipe
            .send(request, deadline)
            .and_then(|()| self.pipe.receive(deadline));
        self.broken = reply.is_err();
        reply
    }
}

fn owner(handle: &OwnedHandle) -> io::Result<String> {
    let mut sid: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `sid` points into `descriptor`, which `Local` keeps until the
    // text has been copied out.
    unsafe {
        let status = GetSecurityInfo(
            handle.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _owned = Local(descriptor);
        sid_string(sid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Never the real service: a daemon may be running on this machine.
    fn service(case: &str) -> String {
        format!("melba-test-{}-{case}", std::process::id())
    }

    fn start(case: &str, handler: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static) -> String {
        let service = service(case);
        let server = Server::bind(&service).unwrap();
        std::thread::spawn(move || server.serve(handler));
        service
    }

    #[test]
    fn a_connection_carries_many_requests() {
        let service = start("many", |request| [b"re:", request].concat());
        let mut client = Client::connect(&service, WAIT).unwrap();
        for text in [&b"play"[..], b"", b"pause"] {
            assert_eq!(client.call(text).unwrap(), [b"re:", text].concat());
        }
    }

    #[test]
    fn a_message_larger_than_the_pipe_buffer_arrives_whole() {
        let service = start("large", <[u8]>::to_vec);
        let message: Vec<u8> = (0..3_000_000u32).map(|n| n as u8).collect();
        let mut client = Client::connect(&service, WAIT).unwrap();
        assert!(client.call(&message).unwrap() == message);
    }

    #[test]
    fn only_one_process_owns_a_service() {
        let service = service("owner");
        let first = Server::bind(&service).unwrap();
        let second = Server::bind(&service).err().unwrap();
        assert_eq!(second.kind(), io::ErrorKind::AddrInUse);
        drop(first);
        assert!(Server::bind(&service).is_ok());
    }

    #[test]
    fn no_daemon_is_reported_at_once() {
        let begun = Instant::now();
        let error = Client::connect(&service("absent"), WAIT).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(begun.elapsed() < WAIT / 2);
    }

    #[test]
    fn a_stuck_daemon_times_out_and_ends_the_connection() {
        let service = start("stuck", |_| {
            std::thread::sleep(Duration::from_secs(2));
            Vec::new()
        });
        let mut client = Client::connect(&service, Duration::from_millis(200)).unwrap();
        assert_eq!(
            client.call(b"x").unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            client.call(b"x").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
    }

    #[test]
    fn a_slow_request_does_not_hold_up_another_frontend() {
        let service = start("parallel", |request| {
            if request == b"slow" {
                std::thread::sleep(Duration::from_secs(2));
            }
            request.to_vec()
        });
        let slow = service.clone();
        let slow = std::thread::spawn(move || Client::connect(&slow, WAIT)?.call(b"slow"));
        let begun = Instant::now();
        let mut client = Client::connect(&service, WAIT).unwrap();
        assert_eq!(client.call(b"quick").unwrap(), b"quick");
        assert!(begun.elapsed() < Duration::from_secs(1));
        assert_eq!(slow.join().unwrap().unwrap(), b"slow");
    }

    #[test]
    fn an_impossible_length_ends_the_connection_and_not_the_server() {
        let service = start("length", <[u8]>::to_vec);
        let bad = Client::connect(&service, WAIT).unwrap();
        let deadline = Some(Instant::now() + WAIT);
        bad.pipe.write_all(&[0xFF; 4], deadline).unwrap();
        assert!(bad.pipe.receive(deadline).is_err());
        let mut good = Client::connect(&service, WAIT).unwrap();
        assert_eq!(good.call(b"ok").unwrap(), b"ok");
    }
}
