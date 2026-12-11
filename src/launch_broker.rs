use std::error::Error;
use std::ffi::OsString;
use std::fmt::{Display, Formatter};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateMutexW, CreateProcessW, GetCurrentProcess, OpenMutexW, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, MB_ICONERROR, MB_OK, MessageBoxW, SW_HIDE,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::control::TrayInstance;
use crate::diagnostics::{self, Level};
use crate::win32_tray::{find_host_window, request_open};

pub const REGISTERED_TASK_NAME: &str = r"\SBMS\Tray-7EB4D7A8-16A9-4B6F-82E3-31A77BC81B6A";
const MANUAL_LAUNCH_BROKER_MUTEX: &str = r"Local\SBMS-Manual-Launch-Broker-7EB4D7A8";
const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct ManualLaunchGuard(HANDLE);

impl Drop for ManualLaunchGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn acquire_manual_launch_guard() -> Result<ManualLaunchGuard, LaunchError> {
    let name = wide(MANUAL_LAUNCH_BROKER_MUTEX);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|error| LaunchError(format!("Could not acquire launch broker marker: {error}")))?;
    Ok(ManualLaunchGuard(handle))
}

fn is_manual_launch_active() -> Result<bool, LaunchError> {
    let name = wide(MANUAL_LAUNCH_BROKER_MUTEX);
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            Ok(true)
        }
        Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(false),
        Err(error) => Err(LaunchError(format!(
            "Could not read launch broker marker: {error}"
        ))),
    }
}

pub fn is_logon_startup(open_requested: bool) -> Result<bool, LaunchError> {
    Ok(!open_requested && !is_manual_launch_active()?)
}

pub enum LaunchDisposition {
    RunHere(TrayInstance),
    Exit,
}

enum HostClaim<H, C> {
    Existing(H),
    Claimed(C),
}

#[derive(Debug)]
pub struct LaunchError(String);

impl Display for LaunchError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for LaunchError {}

pub fn route_tray(open_requested: bool) -> Result<LaunchDisposition, LaunchError> {
    let elevated = current_process_is_elevated()?;
    if let Some(hwnd) = find_host_window() {
        return route_to_existing(hwnd, open_requested);
    }

    if elevated {
        return claim_or_route_elevated(open_requested);
    }

    diagnostics::log(
        Level::Info,
        "launch",
        "task-handoff",
        None,
        "starting the registered elevated tray task",
    );
    let _guard = acquire_manual_launch_guard()?;
    start_registered_task()?;
    wait_for_host(open_requested)
}

fn wait_for_host(open_requested: bool) -> Result<LaunchDisposition, LaunchError> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(hwnd) = find_host_window() {
            return route_to_existing(hwnd, open_requested);
        }
        if Instant::now() >= deadline {
            return Err(LaunchError(
                "The elevated SBMS tray did not become ready. Repair or reinstall SBMS, then try again."
                    .into(),
            ));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

pub fn ensure_background_tray() -> Result<(), LaunchError> {
    if let Some(hwnd) = find_host_window() {
        route_to_existing(hwnd, false)?;
        return Ok(());
    }

    diagnostics::log(
        Level::Info,
        "launch",
        "ensure-background-tray",
        None,
        "starting the elevated background tray host for CLI control",
    );
    let _guard = acquire_manual_launch_guard()?;
    let cli = std::env::current_exe()
        .map_err(|error| LaunchError(format!("Could not locate the SBMS executable: {error}")))?;
    let tray = cli.with_file_name("sbms-tray.exe");
    if !tray.is_file() {
        start_registered_task()?;
    } else {
        let elevated = current_process_is_elevated()?;
        if elevated || !is_installed_tray(&tray) || start_registered_task().is_err() {
            spawn_sibling_background_tray(&tray, elevated)?;
        }
    }
    wait_for_host(false).map(|_| ())
}

fn is_installed_tray(tray: &Path) -> bool {
    // The installer registers its --background task for the tray under InstallLocation.
    let mut path = vec![0u16; 32_768];
    let mut bytes = (path.len() * size_of::<u16>()) as u32;
    let key = w!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{7EB4D7A8-16A9-4B6F-82E3-31A77BC81B6A}_is1"
    );
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("InstallLocation"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if result.is_err() || bytes <= 2 {
        return false;
    }
    let directory = OsString::from_wide(&path[..bytes as usize / 2 - 1]);
    let installed = Path::new(&directory).join("sbms-tray.exe");
    matches!((installed.canonicalize(), tray.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn spawn_sibling_background_tray(tray: &Path, elevated: bool) -> Result<(), LaunchError> {
    let path: Vec<u16> = tray.as_os_str().encode_wide().chain(Some(0)).collect();
    let executable = PCWSTR(path.as_ptr());
    let result = if elevated {
        // A long-lived tray must not keep inheritable CLI output pipes open.
        let mut command = wide("sbms-tray.exe --background");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                executable,
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &startup,
                &mut process,
            )
            .map(|()| {
                let _ = CloseHandle(process.hThread);
                let _ = CloseHandle(process.hProcess);
            })
        }
    } else {
        let mut execute = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: executable,
            lpParameters: w!("--background"),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut execute) }
    };
    result.map_err(|error| {
        LaunchError(format!(
            "Could not start SBMS tray at {}: {error}",
            tray.display()
        ))
    })
}

pub fn tray_open_requested(
    arguments: impl IntoIterator<Item = OsString>,
) -> Result<bool, LaunchError> {
    let mut arguments = arguments.into_iter();
    let open_requested = match arguments.next() {
        None => true,
        Some(argument) if argument == "--open" => true,
        Some(argument) if argument == "--background" => false,
        Some(argument) => {
            return Err(LaunchError(format!(
                "unsupported SBMS tray argument: {}",
                argument.to_string_lossy()
            )));
        }
    };
    if let Some(argument) = arguments.next() {
        return Err(LaunchError(format!(
            "unsupported SBMS tray argument: {}",
            argument.to_string_lossy()
        )));
    }
    Ok(open_requested)
}

pub fn show_launch_error(error: &dyn Error) {
    let message = wide(&format!("SBMS could not start.\n\n{error}"));
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            w!("SBMS"),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn route_to_existing(hwnd: HWND, open_requested: bool) -> Result<LaunchDisposition, LaunchError> {
    if !window_process_is_elevated(hwnd)? {
        return Err(LaunchError(
            "A non-elevated SBMS tray is already running. Exit it from the tray menu, then open SBMS again."
                .into(),
        ));
    }
    if open_requested {
        request_open(hwnd).map_err(|error| {
            LaunchError(format!("Could not open the running SBMS tray: {error}"))
        })?;
    }
    Ok(LaunchDisposition::Exit)
}

fn claim_or_route_elevated(open_requested: bool) -> Result<LaunchDisposition, LaunchError> {
    let deadline = Instant::now() + START_TIMEOUT;
    let claim = poll_host_or_claim(
        find_host_window,
        || TrayInstance::acquire().map_err(LaunchError),
        || {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL_INTERVAL);
            true
        },
    )?;
    match claim {
        Some(HostClaim::Existing(hwnd)) => route_to_existing(hwnd, open_requested),
        Some(HostClaim::Claimed(instance)) => {
            diagnostics::log(
                Level::Debug,
                "launch",
                "route",
                None,
                "elevated tray process claimed the UI host",
            );
            Ok(LaunchDisposition::RunHere(instance))
        }
        None => Err(LaunchError(
            "Another elevated SBMS tray owns the host lock but did not become ready. Repair or reinstall SBMS, then try again."
                .into(),
        )),
    }
}

fn poll_host_or_claim<H, C, E>(
    mut find_host: impl FnMut() -> Option<H>,
    mut try_claim: impl FnMut() -> Result<Option<C>, E>,
    mut wait_for_retry: impl FnMut() -> bool,
) -> Result<Option<HostClaim<H, C>>, E> {
    loop {
        if let Some(host) = find_host() {
            return Ok(Some(HostClaim::Existing(host)));
        }
        if let Some(claim) = try_claim()? {
            return Ok(Some(HostClaim::Claimed(claim)));
        }
        if !wait_for_retry() {
            return Ok(None);
        }
    }
}

fn start_registered_task() -> Result<(), LaunchError> {
    let system_root = std::env::var_os("SystemRoot")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| LaunchError("Windows did not provide the SystemRoot path.".into()))?;
    let executable = PathBuf::from(system_root)
        .join("System32")
        .join("schtasks.exe");
    let status = Command::new(&executable)
        .args(["/Run", "/TN", REGISTERED_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            LaunchError(format!(
                "Could not start the registered SBMS task at {}: {error}",
                executable.display()
            ))
        })?;
    if !status.success() {
        return Err(LaunchError(format!(
            "The registered SBMS startup task failed with exit code {}. Repair or reinstall SBMS.",
            status.code().unwrap_or(-1)
        )));
    }
    Ok(())
}

fn current_process_is_elevated() -> Result<bool, LaunchError> {
    token_is_elevated(unsafe { GetCurrentProcess() })
}

fn window_process_is_elevated(hwnd: HWND) -> Result<bool, LaunchError> {
    let mut process_id = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    }
    if process_id == 0 {
        return Err(LaunchError(
            "Could not identify the running SBMS tray process.".into(),
        ));
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
        .map_err(|error| {
            LaunchError(format!("Could not inspect the running SBMS tray: {error}"))
        })?;
    let result = token_is_elevated(process);
    unsafe {
        let _ = CloseHandle(process);
    }
    result
}

fn token_is_elevated(process: HANDLE) -> Result<bool, LaunchError> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(|error| {
        LaunchError(format!("Could not inspect the SBMS process token: {error}"))
    })?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result
        .map(|()| elevation.TokenIsElevated != 0)
        .map_err(|error| LaunchError(format!("Could not read the SBMS elevation state: {error}")))
}

fn wide(value: &str) -> Vec<u16> {
    let mut encoded: Vec<u16> = value.encode_utf16().collect();
    encoded.push(0);
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_launch_marker_suppresses_background_mapping_until_released() {
        assert!(is_logon_startup(false).unwrap());
        assert!(!is_logon_startup(true).unwrap());
        let guard = acquire_manual_launch_guard().unwrap();
        assert!(!is_logon_startup(false).unwrap());
        drop(guard);
        assert!(is_logon_startup(false).unwrap());
    }

    #[test]
    fn polling_reuses_a_ready_host_or_claims_a_released_mutex() {
        for existing in [true, false] {
            let mut host_checks = 0;
            let mut claim_attempts = 0;
            let mut waits = 0;
            let result = poll_host_or_claim(
                || {
                    host_checks += 1;
                    (existing && host_checks == 2).then_some("host")
                },
                || {
                    claim_attempts += 1;
                    Ok::<_, ()>((!existing && claim_attempts == 2).then_some("claim"))
                },
                || {
                    waits += 1;
                    true
                },
            )
            .unwrap();
            assert_eq!(waits, 1);
            match result {
                Some(HostClaim::Existing("host")) => {
                    assert!(existing);
                    assert_eq!(claim_attempts, 1);
                }
                Some(HostClaim::Claimed("claim")) => assert!(!existing),
                _ => panic!("unexpected host claim"),
            }
        }
    }
}
