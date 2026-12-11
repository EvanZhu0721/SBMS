use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_ABANDONED, WAIT_EVENT, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentProcess, INFINITE, OpenEventW,
    OpenMutexW, OpenProcessToken, ReleaseMutex, ResetEvent, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR, w};

const TRAY_MUTEX: PCWSTR = w!("Local\\SBMSTray-v1");
const SHUTDOWN_EVENT: PCWSTR = w!("Local\\SBMSShutdown-v1");
const CONFIG_RELOAD_EVENT: PCWSTR = w!("Local\\SBMSConfigReload-v1");

const DEFAULT_CONTROL_PREFIX: &str = "Local\\SBMSMappingControl-v1";
const SHM_TOTAL_BYTES: usize = 4096;
const HEADER_BYTES: usize = size_of::<SharedControlHeader>();
const REQUEST_OFFSET: usize = HEADER_BYTES;
const MAX_REQUEST_BYTES: usize = 1024 - HEADER_BYTES;
const RESPONSE_OFFSET: usize = 1024;
const MAX_RESPONSE_BYTES: usize = SHM_TOTAL_BYTES - RESPONSE_OFFSET;
const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(45);
const BIND_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingControlCommand {
    Start,
    Stop,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MappingControlResponse {
    Started { groups: usize },
    AlreadyRunning { groups: usize },
    Stopped,
    NotRunning,
    Failed { message: String },
}

#[repr(C)]
struct SharedControlHeader {
    request_id: AtomicU64,
    response_id: AtomicU64,
    request_len: AtomicU32,
    response_len: AtomicU32,
}

struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct MappedControlView {
    _mapping: OwnedHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for MappedControlView {}
unsafe impl Sync for MappedControlView {}

impl MappedControlView {
    fn base(&self) -> *mut u8 {
        self.view.Value.cast::<u8>()
    }

    fn header(&self) -> &SharedControlHeader {
        unsafe { &*self.base().cast::<SharedControlHeader>() }
    }
}

impl Drop for MappedControlView {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

struct MappingControlShared {
    _mutex: OwnedHandle,
    req_event: OwnedHandle,
    resp_event: OwnedHandle,
    stop_event: OwnedHandle,
    shm: MappedControlView,
}

impl MappingControlShared {
    fn write_response(&self, id: u64, response: &MappingControlResponse) {
        let bytes = encode_response(response);
        let header = self.shm.header();
        unsafe {
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.shm.base().add(RESPONSE_OFFSET),
                bytes.len(),
            );
        }
        header
            .response_len
            .store(bytes.len() as u32, Ordering::Release);
        header.response_id.store(id, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.resp_event.raw());
        }
    }
}

pub struct MappingControlResponder {
    id: u64,
    shared: Arc<MappingControlShared>,
    responded: bool,
}

impl MappingControlResponder {
    pub fn respond(mut self, response: MappingControlResponse) {
        self.responded = true;
        self.shared.write_response(self.id, &response);
    }
}

impl Drop for MappingControlResponder {
    fn drop(&mut self) {
        if !self.responded {
            self.shared.write_response(
                self.id,
                &MappingControlResponse::Failed {
                    message: "SBMS tray exited before completing the command".into(),
                },
            );
        }
    }
}

pub struct BoundMappingControl {
    shared: Arc<MappingControlShared>,
}

pub struct MappingControlServer {
    shared: Arc<MappingControlShared>,
    worker: Option<JoinHandle<()>>,
}

impl BoundMappingControl {
    pub fn bind() -> Result<Self, String> {
        Self::bind_with_prefix(DEFAULT_CONTROL_PREFIX)
    }

    fn bind_with_prefix(prefix: &str) -> Result<Self, String> {
        let descriptor = UserIpcSecurityDescriptor::for_current_user()?;
        let attributes = descriptor.attributes();
        let names = ControlNames::new(prefix);

        let mutex = unsafe { CreateMutexW(Some(&attributes), false, names.mutex_pcwstr()) }
            .map_err(|error| format!("CreateMutexW(mapping control) failed: {error}"))?;
        let mutex = OwnedHandle(mutex);

        let req_event =
            unsafe { CreateEventW(Some(&attributes), false, false, names.req_pcwstr()) }
                .map_err(|error| format!("CreateEventW(mapping control req) failed: {error}"))?;
        let req_event = OwnedHandle(req_event);

        let resp_event =
            unsafe { CreateEventW(Some(&attributes), true, false, names.resp_pcwstr()) }
                .map_err(|error| format!("CreateEventW(mapping control resp) failed: {error}"))?;
        let resp_event = OwnedHandle(resp_event);

        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|error| format!("CreateEventW(mapping control stop) failed: {error}"))?;
        let stop_event = OwnedHandle(stop_event);

        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                0,
                SHM_TOTAL_BYTES as u32,
                names.shm_pcwstr(),
            )
        }
        .map_err(|error| format!("CreateFileMappingW(mapping control) failed: {error}"))?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return Err("another SBMS mapping control server is already active".into());
        }
        let mapping = OwnedHandle(mapping);
        let view = unsafe {
            MapViewOfFile(
                mapping.raw(),
                FILE_MAP(FILE_MAP_READ.0 | FILE_MAP_WRITE.0),
                0,
                0,
                SHM_TOTAL_BYTES,
            )
        };
        if view.Value.is_null() {
            return Err(format!(
                "MapViewOfFile(mapping control) failed: {}",
                windows::core::Error::from_thread()
            ));
        }
        unsafe {
            ptr::write_bytes(view.Value.cast::<u8>(), 0, SHM_TOTAL_BYTES);
        }

        Ok(Self {
            shared: Arc::new(MappingControlShared {
                _mutex: mutex,
                req_event,
                resp_event,
                stop_event,
                shm: MappedControlView {
                    _mapping: mapping,
                    view,
                },
            }),
        })
    }

    pub fn start(
        self,
        handler: impl Fn(MappingControlCommand, MappingControlResponder) + Send + 'static,
    ) -> Result<MappingControlServer, String> {
        let shared = Arc::clone(&self.shared);
        let worker = thread::Builder::new()
            .name("sbms-mapping-control".into())
            .spawn(move || run_control_loop(shared, handler))
            .map_err(|error| format!("failed to start mapping control listener: {error}"))?;
        Ok(MappingControlServer {
            shared: self.shared,
            worker: Some(worker),
        })
    }
}

impl Drop for MappingControlServer {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.shared.stop_event.raw());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_control_loop(
    shared: Arc<MappingControlShared>,
    handler: impl Fn(MappingControlCommand, MappingControlResponder),
) {
    let handles = [shared.stop_event.raw(), shared.req_event.raw()];
    loop {
        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_FAILED {
            break;
        }
        if wait != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            continue;
        }
        let header = shared.shm.header();
        let id = header.request_id.load(Ordering::Acquire);
        if id == 0 {
            continue;
        }
        let len = header.request_len.load(Ordering::Acquire) as usize;
        let responder = MappingControlResponder {
            id,
            shared: Arc::clone(&shared),
            responded: false,
        };
        if len == 0 || len > MAX_REQUEST_BYTES {
            responder.respond(MappingControlResponse::Failed {
                message: format!("invalid control request length: {len}"),
            });
            continue;
        }
        let mut payload = vec![0u8; len];
        unsafe {
            ptr::copy_nonoverlapping(
                shared.shm.base().add(REQUEST_OFFSET),
                payload.as_mut_ptr(),
                len,
            );
        }
        match serde_json::from_slice::<MappingControlCommand>(&payload) {
            Ok(command) => handler(command, responder),
            Err(error) => responder.respond(MappingControlResponse::Failed {
                message: format!("invalid control request payload: {error}"),
            }),
        }
    }
}

fn encode_response(response: &MappingControlResponse) -> Vec<u8> {
    if let Ok(bytes) = serde_json::to_vec(response)
        && bytes.len() <= MAX_RESPONSE_BYTES
    {
        return bytes;
    }
    if let MappingControlResponse::Failed { message } = response {
        let mut truncated = message.clone();
        while truncated.len() > 512 {
            truncated.pop();
        }
        truncated.push('…');
        if let Ok(bytes) =
            serde_json::to_vec(&MappingControlResponse::Failed { message: truncated })
            && bytes.len() <= MAX_RESPONSE_BYTES
        {
            return bytes;
        }
    }
    br#"{"status":"failed","message":"control response exceeded buffer capacity"}"#.to_vec()
}

pub fn request_mapping_control(
    command: MappingControlCommand,
) -> Result<MappingControlResponse, String> {
    let deadline = Instant::now() + BIND_RETRY_TIMEOUT;
    loop {
        if let Some(response) = request_mapping_control_with_prefix(
            DEFAULT_CONTROL_PREFIX,
            command,
            DEFAULT_CONTROL_TIMEOUT,
        )? {
            return Ok(response);
        }
        if Instant::now() >= deadline {
            return Err("the running SBMS tray did not expose its control channel".into());
        }
        thread::sleep(BIND_RETRY_INTERVAL);
    }
}

pub fn request_mapping_control_if_running(
    command: MappingControlCommand,
) -> Result<Option<MappingControlResponse>, String> {
    request_mapping_control_with_prefix(DEFAULT_CONTROL_PREFIX, command, DEFAULT_CONTROL_TIMEOUT)
}

fn request_mapping_control_with_prefix(
    prefix: &str,
    command: MappingControlCommand,
    timeout: Duration,
) -> Result<Option<MappingControlResponse>, String> {
    let names = ControlNames::new(prefix);
    let mapping = match unsafe {
        OpenFileMappingW(
            FILE_MAP_READ.0 | FILE_MAP_WRITE.0,
            false,
            names.shm_pcwstr(),
        )
    } {
        Ok(handle) => OwnedHandle(handle),
        Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(None),
        Err(error) => return Err(format!("OpenFileMappingW(mapping control) failed: {error}")),
    };
    let mutex =
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, names.mutex_pcwstr()) } {
            Ok(handle) => OwnedHandle(handle),
            Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(None),
            Err(error) => return Err(format!("OpenMutexW(mapping control) failed: {error}")),
        };
    let req_event = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, names.req_pcwstr()) } {
        Ok(handle) => OwnedHandle(handle),
        Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(None),
        Err(error) => return Err(format!("OpenEventW(mapping control req) failed: {error}")),
    };
    let resp_event = match unsafe {
        OpenEventW(
            EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            false,
            names.resp_pcwstr(),
        )
    } {
        Ok(handle) => OwnedHandle(handle),
        Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(None),
        Err(error) => return Err(format!("OpenEventW(mapping control resp) failed: {error}")),
    };

    let view = unsafe {
        MapViewOfFile(
            mapping.raw(),
            FILE_MAP(FILE_MAP_READ.0 | FILE_MAP_WRITE.0),
            0,
            0,
            SHM_TOTAL_BYTES,
        )
    };
    if view.Value.is_null() {
        return Err(format!(
            "MapViewOfFile(mapping control client) failed: {}",
            windows::core::Error::from_thread()
        ));
    }
    let shm = MappedControlView {
        _mapping: mapping,
        view,
    };

    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    let lock_wait = unsafe { WaitForSingleObject(mutex.raw(), timeout_ms) };
    if lock_wait == WAIT_TIMEOUT {
        return Err("timed out waiting for another SBMS control operation to finish".into());
    }
    if lock_wait != WAIT_OBJECT_0 && lock_wait != WAIT_ABANDONED {
        return Err(format!(
            "WaitForSingleObject(mapping control mutex) failed: {}",
            lock_wait.0
        ));
    }
    let _mutex_guard = MutexReleaseGuard(mutex.raw());

    let payload = serde_json::to_vec(&command)
        .map_err(|error| format!("failed to encode control command: {error}"))?;
    if payload.len() > MAX_REQUEST_BYTES {
        return Err("control command exceeded request buffer capacity".into());
    }

    let header = shm.header();
    let id = header
        .request_id
        .load(Ordering::Acquire)
        .wrapping_add(1)
        .max(1);
    unsafe {
        ptr::copy_nonoverlapping(
            payload.as_ptr(),
            shm.base().add(REQUEST_OFFSET),
            payload.len(),
        );
    }
    header
        .request_len
        .store(payload.len() as u32, Ordering::Release);
    unsafe { ResetEvent(resp_event.raw()) }
        .map_err(|error| format!("ResetEvent(mapping control resp) failed: {error}"))?;
    header.request_id.store(id, Ordering::Release);
    unsafe { SetEvent(req_event.raw()) }
        .map_err(|error| format!("SetEvent(mapping control req) failed: {error}"))?;

    let resp_wait = unsafe { WaitForSingleObject(resp_event.raw(), timeout_ms) };
    if resp_wait == WAIT_TIMEOUT {
        return Err("timed out waiting for the SBMS tray to finish the mapping operation".into());
    }
    if resp_wait != WAIT_OBJECT_0 {
        return Err(format!(
            "WaitForSingleObject(mapping control resp) failed: {}",
            resp_wait.0
        ));
    }
    if header.response_id.load(Ordering::Acquire) != id {
        return Err("received an out-of-order response from the SBMS tray".into());
    }
    let len = header.response_len.load(Ordering::Acquire) as usize;
    if len == 0 || len > MAX_RESPONSE_BYTES {
        return Err(format!(
            "received invalid control response length from SBMS tray: {len}"
        ));
    }
    let mut response_bytes = vec![0u8; len];
    unsafe {
        ptr::copy_nonoverlapping(
            shm.base().add(RESPONSE_OFFSET),
            response_bytes.as_mut_ptr(),
            len,
        );
    }
    let response = serde_json::from_slice(&response_bytes)
        .map_err(|error| format!("invalid control response from SBMS tray: {error}"))?;
    Ok(Some(response))
}

struct MutexReleaseGuard(HANDLE);

impl Drop for MutexReleaseGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
        }
    }
}

struct ControlNames {
    mutex: Vec<u16>,
    shm: Vec<u16>,
    req: Vec<u16>,
    resp: Vec<u16>,
}

impl ControlNames {
    fn new(prefix: &str) -> Self {
        Self {
            mutex: wide(&format!("{prefix}-Mutex")),
            shm: wide(&format!("{prefix}-Shm")),
            req: wide(&format!("{prefix}-Req")),
            resp: wide(&format!("{prefix}-Resp")),
        }
    }

    fn mutex_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.mutex.as_ptr())
    }

    fn shm_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.shm.as_ptr())
    }

    fn req_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.req.as_ptr())
    }

    fn resp_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.resp.as_ptr())
    }
}

struct UserIpcSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl UserIpcSecurityDescriptor {
    fn for_current_user() -> Result<Self, String> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|error| format!("OpenProcessToken: {error}"))?;
        let mut length = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut length) };
        let mut token_user = vec![0u8; length as usize];
        let result = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(token_user.as_mut_ptr().cast()),
                length,
                &mut length,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        result.map_err(|error| format!("GetTokenInformation: {error}"))?;

        let user = unsafe { &*token_user.as_ptr().cast::<TOKEN_USER>() };
        let mut sid = PWSTR::null();
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) }
            .map_err(|error| format!("ConvertSidToStringSidW: {error}"))?;
        let sid_text = unsafe { sid.to_string() };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid.0.cast::<c_void>())));
        }
        let sid_text = sid_text.map_err(|error| format!("user SID: {error}"))?;

        let sddl = wide(&format!(
            "D:P(A;;GA;;;{sid_text})(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)"
        ));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|error| format!("security descriptor: {error}"))?;
        Ok(Self(descriptor))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for UserIpcSecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    let mut encoded: Vec<u16> = value.encode_utf16().collect();
    encoded.push(0);
    encoded
}

pub struct TrayInstance(HANDLE);

impl TrayInstance {
    pub fn acquire() -> Result<Option<Self>, String> {
        let descriptor = UserIpcSecurityDescriptor::for_current_user()?;
        let attributes = descriptor.attributes();
        let handle = unsafe { CreateMutexW(Some(&attributes), true, TRAY_MUTEX) }
            .map_err(|error| format!("CreateMutexW(tray) failed: {error}"))?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}

impl Drop for TrayInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn listen_for_shutdown(callback: impl FnOnce() + Send + 'static) -> Result<(), String> {
    let descriptor = UserIpcSecurityDescriptor::for_current_user()?;
    let attributes = descriptor.attributes();
    let event = unsafe { CreateEventW(Some(&attributes), false, false, SHUTDOWN_EVENT) }
        .map_err(|error| format!("CreateEventW(shutdown) failed: {error}"))?;
    let event_value = event.0 as usize;
    thread::Builder::new()
        .name("sbms-shutdown-listener".into())
        .spawn(move || {
            let event = HANDLE(event_value as *mut _);
            unsafe {
                let _ = WaitForSingleObject(event, INFINITE);
                let _ = CloseHandle(event);
            }
            callback();
        })
        .map(|_| ())
        .map_err(|error| {
            unsafe {
                let _ = CloseHandle(event);
            }
            format!("failed to start shutdown listener: {error}")
        })
}

pub fn signal_shutdown() -> Result<bool, String> {
    let event = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, SHUTDOWN_EVENT) } {
        Ok(event) => event,
        Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(false),
        Err(error) => return Err(format!("OpenEventW(shutdown) failed: {error}")),
    };
    let result = unsafe { SetEvent(event) }
        .map(|()| true)
        .map_err(|error| format!("SetEvent(shutdown) failed: {error}"));
    unsafe {
        let _ = CloseHandle(event);
    }
    result
}

pub fn listen_for_config_reload(callback: impl Fn() + Send + 'static) -> Result<(), String> {
    let descriptor = UserIpcSecurityDescriptor::for_current_user()?;
    let attributes = descriptor.attributes();
    let event = unsafe { CreateEventW(Some(&attributes), false, false, CONFIG_RELOAD_EVENT) }
        .map_err(|error| format!("CreateEventW(config reload) failed: {error}"))?;
    let event_value = event.0 as usize;
    thread::Builder::new()
        .name("sbms-config-reload-listener".into())
        .spawn(move || {
            let event = HANDLE(event_value as *mut _);
            loop {
                let wait = unsafe { WaitForSingleObject(event, INFINITE) };
                if wait == WAIT_FAILED {
                    break;
                }
                callback();
            }
            unsafe {
                let _ = CloseHandle(event);
            }
        })
        .map(|_| ())
        .map_err(|error| {
            unsafe {
                let _ = CloseHandle(event);
            }
            format!("failed to start config reload listener: {error}")
        })
}

pub fn signal_config_reload() -> Result<bool, String> {
    let event = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, CONFIG_RELOAD_EVENT) } {
        Ok(event) => event,
        Err(_error) if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND => return Ok(false),
        Err(error) => return Err(format!("OpenEventW(config reload) failed: {error}")),
    };
    let result = unsafe { SetEvent(event) }
        .map(|()| true)
        .map_err(|error| format!("SetEvent(config reload) failed: {error}"));
    unsafe {
        let _ = CloseHandle(event);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_prefix(label: &str) -> String {
        format!(
            "Local\\SBMSMappingControlTest-{}-{}-{label}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn missing_server_returns_none_immediately() {
        let prefix = unique_prefix("missing");
        let response = request_mapping_control_with_prefix(
            &prefix,
            MappingControlCommand::Stop,
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(response, None);
    }

    #[test]
    fn control_server_round_trips_async_responses_and_dropped_responders() {
        let prefix = unique_prefix("roundtrip");
        let server = BoundMappingControl::bind_with_prefix(&prefix)
            .unwrap()
            .start(|command, responder| match command {
                MappingControlCommand::Start => {
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(20));
                        responder.respond(MappingControlResponse::Started { groups: 2 });
                    });
                }
                MappingControlCommand::Stop => {
                    // Simulate a host dropping a pending responder on exit.
                    drop(responder);
                }
            })
            .unwrap();

        let started = request_mapping_control_with_prefix(
            &prefix,
            MappingControlCommand::Start,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(started, Some(MappingControlResponse::Started { groups: 2 }));

        let dropped = request_mapping_control_with_prefix(
            &prefix,
            MappingControlCommand::Stop,
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(matches!(
            dropped,
            Some(MappingControlResponse::Failed { message })
                if message.contains("exited before completing")
        ));

        drop(server);
        let after_stop = request_mapping_control_with_prefix(
            &prefix,
            MappingControlCommand::Stop,
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(after_stop, None);
    }
}
