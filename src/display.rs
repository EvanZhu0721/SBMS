use std::error::Error;
use std::fmt::{Display as FmtDisplay, Formatter};
use std::mem::size_of;
use std::thread;
use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DICS_FLAG_GLOBAL, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DIREG_DEV, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SetupDiDestroyDeviceInfoList, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiOpenDevRegKey, SetupDiOpenDeviceInterfaceW,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_ROTATION_IDENTITY, DISPLAYCONFIG_ROTATION_ROTATE90,
    DISPLAYCONFIG_ROTATION_ROTATE180, DISPLAYCONFIG_ROTATION_ROTATE270,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GUID_DEVINTERFACE_MONITOR, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig, SDC_APPLY, SDC_SAVE_TO_DATABASE, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID, RECT};
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, CDS_NORESET, CDS_SET_PRIMARY, CDS_TYPE, CDS_UPDATEREGISTRY,
    ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
    DM_DISPLAYORIENTATION, DM_INTERLACED, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, DMDO_90,
    DMDO_180, DMDO_270, DMDO_DEFAULT, EDS_ROTATEDMODE, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsExW,
};
use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_SHA1_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptHash,
    BCryptOpenAlgorithmProvider,
};
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, REG_BINARY, REG_VALUE_TYPE, RegCloseKey, RegQueryValueExW,
};
use windows::core::{PCWSTR, w};

use crate::diagnostics::{self, Level};
use crate::geometry::Rotation;
use crate::session_gate::{ConnectorIdentity, VirtualMode, published_connector_identities};

#[derive(Clone, Debug)]
pub struct Display {
    pub id: String,
    /// Current-session GPU owner of a directly connected CCD target.
    pub target_adapter_luid: Option<LUID>,
    /// Session-local CCD source for per-desktop settings, including virtual outputs.
    pub source: (LUID, u32),
    pub connector_index: u32,
    pub sunshine_id: Option<String>,
    pub name: String,
    pub device_name: String,
    pub rect: RECT,
    pub native_width: u32,
    pub native_height: u32,
    pub physical_width_mm: Option<f64>,
    pub physical_height_mm: Option<f64>,
    pub maximum_refresh_millihz: Option<u32>,
    pub rotation: Rotation,
    pub refresh_numerator: u32,
    pub refresh_denominator: u32,
    pub primary: bool,
    pub virtual_display: bool,
}

#[derive(Debug)]
pub enum DisplayError {
    Failure(String),
    IdentityPending(String),
}

impl DisplayError {
    pub(crate) fn identity_pending(message: impl Into<String>) -> Self {
        Self::IdentityPending(message.into())
    }

    pub(crate) fn is_identity_pending(&self) -> bool {
        matches!(self, Self::IdentityPending(_))
    }
}

impl FmtDisplay for DisplayError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failure(message) | Self::IdentityPending(message) => formatter.write_str(message),
        }
    }
}

impl Error for DisplayError {}

pub fn active_displays() -> Result<Vec<Display>, DisplayError> {
    active_displays_with_identity(true)
}

pub fn unique_physical_display(
    displays: &[Display],
    display_id: &str,
) -> Result<Display, DisplayError> {
    let matches: Vec<_> = displays
        .iter()
        .filter(|display| display.id.eq_ignore_ascii_case(display_id))
        .collect();
    let display = match matches.as_slice() {
        [display] => (*display).clone(),
        [] => {
            return Err(DisplayError::Failure(format!(
                "active display id not found: {display_id}"
            )));
        }
        _ => {
            return Err(DisplayError::Failure(format!(
                "display id is ambiguous: {display_id}"
            )));
        }
    };
    if display.virtual_display {
        return Err(DisplayError::Failure(
            "the physical output cannot be the SBMS virtual display".into(),
        ));
    }
    if displays
        .iter()
        .filter(|candidate| {
            candidate
                .device_name
                .eq_ignore_ascii_case(&display.device_name)
        })
        .count()
        != 1
    {
        return Err(DisplayError::Failure(
            "cloned outputs sharing one GDI display name are not supported".into(),
        ));
    }
    Ok(display)
}

pub(crate) fn active_display_topology() -> Result<Vec<Display>, DisplayError> {
    active_displays_with_identity(false)
}

fn active_displays_with_identity(include_identity: bool) -> Result<Vec<Display>, DisplayError> {
    let mut last_error = None;
    for _ in 0..5 {
        match read_active_displays(include_identity) {
            Ok(displays) => return Ok(displays),
            Err(error) if error.is_identity_pending() => return Err(error),
            Err(error) => last_error = Some(error),
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(last_error.expect("display read retry ran at least once"))
}

pub fn apply_display_mode(display: &Display, requested: VirtualMode) -> Result<(), DisplayError> {
    let requested_hz = u64::from(requested.refresh_numerator)
        .checked_add(u64::from(requested.refresh_denominator) / 2)
        .and_then(|value| value.checked_div(u64::from(requested.refresh_denominator)))
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| DisplayError::Failure("requested refresh rate is invalid".into()))?;
    let device_name = wide(&display.device_name);
    let mut mode = find_display_mode(
        PCWSTR(device_name.as_ptr()),
        requested.width,
        requested.height,
        requested_hz,
        Rotation::Deg0,
    )
    .ok_or_else(|| {
        DisplayError::Failure(format!(
            "{} does not expose requested mode {}x{}@{}",
            display.device_name, requested.width, requested.height, requested_hz
        ))
    })?;
    mode.dmPelsWidth = requested.width;
    mode.dmPelsHeight = requested.height;
    mode.Anonymous1.Anonymous2.dmDisplayOrientation = DMDO_DEFAULT;
    mode.dmFields =
        DM_BITSPERPEL | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_DISPLAYORIENTATION;
    let result = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(device_name.as_ptr()),
            Some(&raw const mode),
            None,
            CDS_FULLSCREEN,
            None,
        )
    };
    if result != DISP_CHANGE_SUCCESSFUL {
        return Err(DisplayError::Failure(format!(
            "ChangeDisplaySettingsExW({}) rejected native mode {}x{}@{} with status {}",
            display.device_name, requested.width, requested.height, requested_hz, result.0
        )));
    }
    Ok(())
}

pub fn restore_display_topology(expected: &[Display]) -> Result<(), DisplayError> {
    trace_topology("restore saved", expected);
    let current = match active_displays() {
        Ok(current) => current,
        Err(error) => {
            trace_restore(&format!("initial read failed: {error}"));
            return Err(error);
        }
    };
    trace_topology("restore current", &current);
    for saved in expected.iter().filter(|display| !display.virtual_display) {
        if !current
            .iter()
            .any(|actual| actual.id.eq_ignore_ascii_case(&saved.id))
        {
            trace_restore(&format!(
                "missing saved physical display: device={} id={}; existing restore policy skips absent displays",
                saved.device_name, saved.id
            ));
        }
    }
    let result = restore_display_topology_inner(expected, &current);
    trace_restore(&format!("restore result={result:?}"));
    match active_displays() {
        Ok(displays) => {
            trace_topology("restore final readback", &displays);
            for saved in expected.iter().filter(|display| !display.virtual_display) {
                if !displays
                    .iter()
                    .any(|actual| actual.id.eq_ignore_ascii_case(&saved.id))
                {
                    trace_restore(&format!(
                        "final readback missing saved physical display: device={} id={}",
                        saved.device_name, saved.id
                    ));
                }
            }
        }
        Err(error) => trace_restore(&format!("final readback failed: {error}")),
    }
    result
}

fn trace_restore(message: &str) {
    diagnostics::log(
        Level::Debug,
        "display",
        "topology-restore",
        None,
        format!("pid={} {message}", std::process::id()),
    );
}

pub(crate) fn trace_topology(stage: &str, displays: &[Display]) {
    trace_restore(&format!("{stage}: count={}", displays.len()));
    for display in displays {
        trace_restore(&format!(
            "{stage}: device={} id={} rect={:?} primary={} refresh={}/{} rotation={:?} virtual={}",
            display.device_name,
            display.id,
            display.rect,
            display.primary,
            display.refresh_numerator,
            display.refresh_denominator,
            display.rotation,
            display.virtual_display,
        ));
    }
}

fn restore_display_topology_inner(
    expected: &[Display],
    current: &[Display],
) -> Result<(), DisplayError> {
    let pairs: Vec<_> = expected
        .iter()
        .filter(|d| !d.virtual_display)
        .filter_map(|saved| {
            current
                .iter()
                .find(|actual| actual.id.eq_ignore_ascii_case(&saved.id))
                .map(|actual| (saved, actual))
        })
        .collect();
    if pairs
        .iter()
        .all(|(saved, actual)| same_desktop_mode(saved, actual))
    {
        if pairs
            .iter()
            .any(|(saved, actual)| saved.rect != actual.rect || saved.primary != actual.primary)
        {
            trace_restore("branch=CCD position-only");
            restore_desktop_positions(expected)?;
        } else {
            trace_restore("branch=no-op matched physical displays already restored");
        }
        return Ok(());
    }
    trace_restore("branch=GDI mode-change");
    let mut pending = false;
    for display in expected.iter().filter(|display| !display.virtual_display) {
        let Some(actual) = current
            .iter()
            .find(|actual| actual.id.eq_ignore_ascii_case(&display.id))
        else {
            continue;
        };
        let same_mode = same_desktop_mode(actual, display);
        if actual.rect == display.rect && same_mode && actual.primary == display.primary {
            continue;
        }

        let width = u32::try_from(display.rect.right - display.rect.left)
            .map_err(|_| DisplayError::Failure("saved display width is invalid".into()))?;
        let height = u32::try_from(display.rect.bottom - display.rect.top)
            .map_err(|_| DisplayError::Failure("saved display height is invalid".into()))?;
        let refresh_hz = u64::from(display.refresh_numerator)
            .checked_add(u64::from(display.refresh_denominator) / 2)
            .and_then(|value| value.checked_div(u64::from(display.refresh_denominator)))
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| DisplayError::Failure("saved display refresh rate is invalid".into()))?;
        let device_name = wide(&actual.device_name);
        let mut mode = if same_mode {
            // A position-only restore must not request a new panel timing.
            // Preserve the current driver's mode rather than selecting the
            // first enumerated mode with the same rounded refresh rate.
            let mut mode = current_desktop_mode(&actual.device_name)?;
            mode.Anonymous1.Anonymous2.dmPosition.x = display.rect.left;
            mode.Anonymous1.Anonymous2.dmPosition.y = display.rect.top;
            mode.dmFields = DM_POSITION;
            mode
        } else {
            find_display_mode(
                PCWSTR(device_name.as_ptr()),
                width,
                height,
                refresh_hz,
                display.rotation,
            )
            .ok_or_else(|| {
                DisplayError::Failure(format!(
                    "{} no longer exposes saved mode {}x{}@{}",
                    actual.device_name, width, height, refresh_hz
                ))
            })?
        };
        if !same_mode {
            prepare_topology_mode(&mut mode, display);
        }
        let flags = topology_restore_flags(display, actual);
        trace_restore(&format!(
            "GDI stage device={} id={} flags={:#x} fields={:#x} position=({}, {}) mode={}x{}@{} bpp={} position_only={}",
            actual.device_name,
            actual.id,
            flags.0,
            mode.dmFields.0,
            unsafe { mode.Anonymous1.Anonymous2.dmPosition.x },
            unsafe { mode.Anonymous1.Anonymous2.dmPosition.y },
            mode.dmPelsWidth,
            mode.dmPelsHeight,
            mode.dmDisplayFrequency,
            mode.dmBitsPerPel,
            same_mode,
        ));
        let result = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(device_name.as_ptr()),
                Some(&raw const mode),
                None,
                flags,
                None,
            )
        };
        trace_restore(&format!(
            "ChangeDisplaySettingsExW stage device={} flags={:#x} status={}",
            actual.device_name, flags.0, result.0
        ));
        if result != DISP_CHANGE_SUCCESSFUL {
            return Err(DisplayError::Failure(format!(
                "could not stage saved topology for {}: status {}; saved={:?} {:?} @{}/{} primary={}; current={:?} {:?} @{}/{} primary={}; submitted={}x{}@{} bpp={} fields={:#x} position_only={}",
                actual.device_name,
                result.0,
                display.rect,
                display.rotation,
                display.refresh_numerator,
                display.refresh_denominator,
                display.primary,
                actual.rect,
                actual.rotation,
                actual.refresh_numerator,
                actual.refresh_denominator,
                actual.primary,
                mode.dmPelsWidth,
                mode.dmPelsHeight,
                mode.dmDisplayFrequency,
                mode.dmBitsPerPel,
                mode.dmFields.0,
                same_mode,
            )));
        }
        pending = true;
    }
    if pending {
        let result = unsafe {
            ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE::default(), None)
        };
        trace_restore(&format!(
            "ChangeDisplaySettingsExW apply flags=0x0 status={}",
            result.0
        ));
        if result != DISP_CHANGE_SUCCESSFUL {
            return Err(DisplayError::Failure(format!(
                "could not apply saved physical topology: status {}",
                result.0
            )));
        }
    }
    Ok(())
}

fn restore_desktop_positions(expected: &[Display]) -> Result<(), DisplayError> {
    let (mut path_count, mut mode_count) = (0, 0);
    let status = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    };
    trace_restore(&format!(
        "GetDisplayConfigBufferSizes flags={:#x} status={} paths={} modes={}",
        QDC_ONLY_ACTIVE_PATHS.0, status.0, path_count, mode_count
    ));
    if status != ERROR_SUCCESS {
        return Err(win32_error(
            "GetDisplayConfigBufferSizes(restore)",
            status.0,
        ));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    trace_restore(&format!(
        "QueryDisplayConfig flags={:#x} status={} paths={} modes={}",
        QDC_ONLY_ACTIVE_PATHS.0, status.0, path_count, mode_count
    ));
    if status != ERROR_SUCCESS {
        return Err(win32_error("QueryDisplayConfig(restore)", status.0));
    }
    paths.truncate(path_count as usize);
    modes.truncate(mode_count as usize);
    for path in &paths {
        let target = target_name(path.targetInfo.adapterId, path.targetInfo.id)?;
        let id = wide_string(&target.monitorDevicePath);
        let Some(saved) = expected
            .iter()
            .find(|d| !d.virtual_display && d.id.eq_ignore_ascii_case(&id))
        else {
            continue;
        };
        let index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let source = modes
            .get_mut(index)
            .filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .ok_or_else(|| {
                DisplayError::Failure(format!(
                    "missing source mode while restoring {}",
                    saved.device_name
                ))
            })?;
        trace_restore(&format!(
            "CCD source device={} id={} source_index={} position=({}, {}) -> ({}, {})",
            saved.device_name,
            saved.id,
            index,
            unsafe { source.Anonymous.sourceMode.position.x },
            unsafe { source.Anonymous.sourceMode.position.y },
            saved.rect.left,
            saved.rect.top,
        ));
        source.Anonymous.sourceMode.position.x = saved.rect.left;
        source.Anonymous.sourceMode.position.y = saved.rect.top;
    }
    // Submit the complete active layout at once. Preserve exact panel timings,
    // rotations and unrelated outputs; do not allow Windows to choose new modes.
    let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE;
    let status = unsafe { SetDisplayConfig(Some(&paths), Some(&modes), flags) };
    trace_restore(&format!(
        "SetDisplayConfig flags={:#x} status={} paths={} modes={}",
        flags.0,
        status,
        paths.len(),
        modes.len()
    ));
    if status != 0 {
        return Err(DisplayError::Failure(format!(
            "could not restore complete desktop positions: status {}; requested={:?}",
            status,
            expected
                .iter()
                .filter(|d| !d.virtual_display)
                .map(|d| (&d.device_name, d.rect, d.primary))
                .collect::<Vec<_>>()
        )));
    }
    let actual = active_displays()?;
    for saved in expected.iter().filter(|d| !d.virtual_display) {
        if let Some(current) = actual.iter().find(|d| d.id.eq_ignore_ascii_case(&saved.id))
            && (current.rect != saved.rect
                || current.primary != saved.primary
                || !same_desktop_mode(current, saved))
        {
            return Err(DisplayError::Failure(format!(
                "desktop restore verification failed for {}: saved={:?} primary={} @{}/{}; actual={:?} primary={} @{}/{}",
                current.device_name,
                saved.rect,
                saved.primary,
                saved.refresh_numerator,
                saved.refresh_denominator,
                current.rect,
                current.primary,
                current.refresh_numerator,
                current.refresh_denominator
            )));
        }
    }
    Ok(())
}

fn topology_restore_flags(saved: &Display, actual: &Display) -> CDS_TYPE {
    let mut flags = CDS_UPDATEREGISTRY | CDS_NORESET;
    if saved.primary && !actual.primary {
        flags |= CDS_SET_PRIMARY;
    }
    flags
}

pub(crate) fn same_physical_display(left: &Display, right: &Display) -> bool {
    !left.virtual_display
        && !right.virtual_display
        && left.id.eq_ignore_ascii_case(&right.id)
        && left.rect == right.rect
        && left.primary == right.primary
        && same_desktop_mode(left, right)
}

fn same_desktop_mode(left: &Display, right: &Display) -> bool {
    left.rect.right - left.rect.left == right.rect.right - right.rect.left
        && left.rect.bottom - left.rect.top == right.rect.bottom - right.rect.top
        && left.rotation == right.rotation
        && left.refresh_denominator != 0
        && right.refresh_denominator != 0
        && u64::from(left.refresh_numerator) * u64::from(right.refresh_denominator)
            == u64::from(right.refresh_numerator) * u64::from(left.refresh_denominator)
}

fn find_display_mode(
    device_name: PCWSTR,
    width: u32,
    height: u32,
    refresh_hz: u32,
    rotation: Rotation,
) -> Option<DEVMODEW> {
    for index in 0..u32::MAX {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                device_name,
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                EDS_ROTATEDMODE,
            )
        }
        .as_bool()
        {
            break;
        }
        if display_mode_matches(&mode, width, height, refresh_hz, rotation) {
            return Some(mode);
        }
    }
    None
}

fn display_mode_matches(
    mode: &DEVMODEW,
    width: u32,
    height: u32,
    refresh_hz: u32,
    rotation: Rotation,
) -> bool {
    mode.dmPelsWidth == width
        && mode.dmPelsHeight == height
        && mode.dmDisplayFrequency == refresh_hz
        && unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation } == gdi_orientation(rotation)
}

fn gdi_orientation(
    rotation: Rotation,
) -> windows::Win32::Graphics::Gdi::DEVMODE_DISPLAY_ORIENTATION {
    match rotation {
        Rotation::Deg0 => DMDO_DEFAULT,
        Rotation::Deg90 => DMDO_90,
        Rotation::Deg180 => DMDO_180,
        Rotation::Deg270 => DMDO_270,
    }
}

fn prepare_topology_mode(mode: &mut DEVMODEW, display: &Display) {
    let position = unsafe { &mut mode.Anonymous1.Anonymous2.dmPosition };
    position.x = display.rect.left;
    position.y = display.rect.top;
    mode.Anonymous1.Anonymous2.dmDisplayOrientation = gdi_orientation(display.rotation);
    mode.dmFields = DM_POSITION
        | DM_BITSPERPEL
        | DM_PELSWIDTH
        | DM_PELSHEIGHT
        | DM_DISPLAYFREQUENCY
        | DM_DISPLAYORIENTATION;
}

fn maximum_refresh_millihz(
    device_name: &str,
    current_mode: &DEVMODEW,
    refresh_numerator: u32,
    refresh_denominator: u32,
) -> Option<u32> {
    let name = wide(device_name);
    let current_refresh_millihz = (u64::from(refresh_numerator) * 1000)
        .checked_div(u64::from(refresh_denominator))
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| crate::limits::valid_refresh_millihz(*rate));
    let mut maximum = None;
    for index in 0..u32::MAX {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // Flags 0 excludes modes incompatible with the monitor and other rotations.
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS::default(),
            )
        }
        .as_bool()
        {
            break;
        }
        maximum = maximum.max(compatible_refresh_millihz(
            &mode,
            current_mode,
            current_refresh_millihz,
        ));
    }
    maximum
}

fn compatible_refresh_millihz(
    mode: &DEVMODEW,
    current_mode: &DEVMODEW,
    current_refresh_millihz: Option<u32>,
) -> Option<u32> {
    if mode.dmPelsWidth != current_mode.dmPelsWidth
        || mode.dmPelsHeight != current_mode.dmPelsHeight
        || unsafe { mode.Anonymous1.Anonymous2.dmDisplayOrientation }
            != unsafe { current_mode.Anonymous1.Anonymous2.dmDisplayOrientation }
        || unsafe { mode.Anonymous2.dmDisplayFlags } & DM_INTERLACED.0 != 0
        // Windows uses 0 and 1 to mean the hardware default, not a measured rate.
        || mode.dmDisplayFrequency <= 1
    {
        return None;
    }
    let refresh_millihz = mode.dmDisplayFrequency.checked_mul(1000)?;
    if !crate::limits::valid_refresh_millihz(refresh_millihz) {
        return None;
    }
    // GDI only exposes integer Hz. Keep CCD's precise current rate when it
    // describes the same rounded mode (for example, 59.94 Hz reported as 60).
    Some(match current_refresh_millihz {
        Some(current) if (current + 500) / 1000 == mode.dmDisplayFrequency => current,
        _ => refresh_millihz,
    })
}

fn current_desktop_mode(device_name: &str) -> Result<DEVMODEW, DisplayError> {
    let name = wide(device_name);
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    if !unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS::default(),
        )
    }
    .as_bool()
    {
        return Err(DisplayError::Failure(format!(
            "could not read current desktop mode for {device_name}"
        )));
    }
    Ok(mode)
}

fn desktop_geometry(mode: &DEVMODEW) -> (RECT, Rotation) {
    let fields = unsafe { mode.Anonymous1.Anonymous2 };
    let rotation = match fields.dmDisplayOrientation {
        DMDO_90 => Rotation::Deg90,
        DMDO_180 => Rotation::Deg180,
        DMDO_270 => Rotation::Deg270,
        _ => Rotation::Deg0,
    };
    (
        RECT {
            left: fields.dmPosition.x,
            top: fields.dmPosition.y,
            right: fields.dmPosition.x + mode.dmPelsWidth as i32,
            bottom: fields.dmPosition.y + mode.dmPelsHeight as i32,
        },
        rotation,
    )
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_active_displays(include_identity: bool) -> Result<Vec<Display>, DisplayError> {
    for _ in 0..3 {
        let mut path_count = 0;
        let mut mode_count = 0;
        let size_result = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if size_result != ERROR_SUCCESS {
            return Err(win32_error("GetDisplayConfigBufferSizes", size_result.0));
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let query_result = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_result == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if query_result != ERROR_SUCCESS {
            return Err(win32_error("QueryDisplayConfig", query_result.0));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);

        let mut displays = Vec::with_capacity(paths.len());
        for path in paths {
            let source = device_name(
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                path.sourceInfo.adapterId,
                path.sourceInfo.id,
            )?;
            let target = target_name(path.targetInfo.adapterId, path.targetInfo.id)?;
            let adapter = adapter_name(path.sourceInfo.adapterId)?;
            let mode_index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
            let Some(mode) = modes.get(mode_index) else {
                continue;
            };
            if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                continue;
            }
            let mode = unsafe { mode.Anonymous.sourceMode };
            let rotation = rotation(path.targetInfo.rotation);
            let (native_width, native_height) =
                target_active_size(&path, &modes).unwrap_or(match rotation {
                    Rotation::Deg90 | Rotation::Deg270 => (mode.height, mode.width),
                    Rotation::Deg0 | Rotation::Deg180 => (mode.width, mode.height),
                });
            // CCD source surfaces can remain unrotated; GDI describes desktop coordinates.
            let current_mode = current_desktop_mode(&source)?;
            let (rect, rotation) = desktop_geometry(&current_mode);
            let name = wide_string(&target.monitorFriendlyDeviceName);
            let id = wide_string(&target.monitorDevicePath);
            let virtual_display = is_sbms_adapter(&adapter);
            let connector_index = if virtual_display {
                let identities = published_connector_identities()
                    .map_err(|error| DisplayError::Failure(error.to_string()))?;
                connector_for_target(&identities, path.targetInfo.adapterId, path.targetInfo.id)?
            } else {
                target.connectorInstance
            };
            let maximum_refresh_millihz = if include_identity && !virtual_display {
                maximum_refresh_millihz(
                    &source,
                    &current_mode,
                    path.targetInfo.refreshRate.Numerator,
                    path.targetInfo.refreshRate.Denominator,
                )
            } else {
                None
            };
            let (physical_size, sunshine_id) = if include_identity && !id.is_empty() {
                let monitor_identity = monitor_identity(&id);
                (
                    monitor_identity
                        .as_ref()
                        .and_then(|identity| edid_dimensions_mm(&identity.edid)),
                    sunshine_display_id(&sunshine_device_id_payload(
                        &id,
                        monitor_identity.as_ref(),
                    )),
                )
            } else {
                (None, None)
            };
            displays.push(Display {
                // Windows can publish a target before its PnP path. The driver's
                // stable slot is the virtual source identity throughout its lifetime.
                id: if virtual_display {
                    format!("sbms:connector:{connector_index}")
                } else {
                    id
                },
                source: (path.sourceInfo.adapterId, path.sourceInfo.id),
                target_adapter_luid: (!matches!(
                    path.targetInfo.outputTechnology,
                    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
                        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST
                ))
                .then_some(path.targetInfo.adapterId),
                connector_index,
                sunshine_id,
                name: display_name(&name, physical_size, &source),
                device_name: source,
                rect,
                native_width,
                native_height,
                physical_width_mm: physical_size.map(|size| size.0),
                physical_height_mm: physical_size.map(|size| size.1),
                maximum_refresh_millihz,
                rotation,
                refresh_numerator: path.targetInfo.refreshRate.Numerator,
                refresh_denominator: path.targetInfo.refreshRate.Denominator,
                primary: rect.left == 0 && rect.top == 0,
                virtual_display,
            });
        }
        return Ok(displays);
    }

    Err(DisplayError::Failure(
        "display topology kept changing while it was read".into(),
    ))
}

fn target_active_size(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<(u32, u32)> {
    let index = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
    let mode = modes.get(index)?;
    if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_TARGET {
        return None;
    }
    let target = unsafe { mode.Anonymous.targetMode };
    let active = target.targetVideoSignalInfo.activeSize;
    (active.cx > 0 && active.cy > 0).then_some((active.cx, active.cy))
}

fn rotation(value: windows::Win32::Devices::Display::DISPLAYCONFIG_ROTATION) -> Rotation {
    match value {
        DISPLAYCONFIG_ROTATION_ROTATE90 => Rotation::Deg90,
        DISPLAYCONFIG_ROTATION_ROTATE180 => Rotation::Deg180,
        DISPLAYCONFIG_ROTATION_ROTATE270 => Rotation::Deg270,
        DISPLAYCONFIG_ROTATION_IDENTITY => Rotation::Deg0,
        _ => Rotation::Deg0,
    }
}

struct DeviceInfoSet(HDEVINFO);

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

#[derive(Debug)]
struct MonitorIdentity {
    instance_id: String,
    edid: Vec<u8>,
}

fn display_name(name: &str, physical_size: Option<(f64, f64)>, device_name: &str) -> String {
    if !name.trim().is_empty() {
        return name.to_owned();
    }
    match physical_size {
        Some((width, height)) => {
            format!("{:.1}-inch display", width.hypot(height) / 25.4)
        }
        None => device_name.to_owned(),
    }
}

fn monitor_identity(monitor_device_path: &str) -> Option<MonitorIdentity> {
    let (device_info_set, device_info) = open_monitor_device(monitor_device_path)?;
    let instance_id = device_instance_id(device_info_set.0, &device_info).unwrap_or_default();
    let edid = monitor_edid(device_info_set.0, &device_info).unwrap_or_default();
    Some(MonitorIdentity { instance_id, edid })
}

fn connector_for_target(
    identities: &[ConnectorIdentity],
    adapter_id: windows::Win32::Foundation::LUID,
    target_id: u32,
) -> Result<u32, DisplayError> {
    identities.iter().find(|identity| {
        identity.adapter_low == adapter_id.LowPart
            && identity.adapter_high == adapter_id.HighPart
            && identity.target_id == target_id
    }).map(|identity| identity.connector_index).ok_or_else(|| {
        DisplayError::identity_pending(format!(
            "driver has not published the Windows target identity: adapter={:08x}:{:08x} target={target_id}",
            adapter_id.HighPart as u32, adapter_id.LowPart,
        ))
    })
}

fn open_monitor_device(monitor_device_path: &str) -> Option<(DeviceInfoSet, SP_DEVINFO_DATA)> {
    let device_path: Vec<u16> = monitor_device_path
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let device_info_set = DeviceInfoSet(
        unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVINTERFACE_MONITOR),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .ok()?,
    );

    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    unsafe {
        SetupDiOpenDeviceInterfaceW(
            device_info_set.0,
            PCWSTR(device_path.as_ptr()),
            0,
            Some(&mut interface),
        )
    }
    .ok()?;

    let mut required_size = 0;
    let _ = unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            device_info_set.0,
            &interface,
            None,
            0,
            Some(&mut required_size),
            None,
        )
    };
    if required_size < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
        return None;
    }

    let word_count = (required_size as usize).div_ceil(size_of::<usize>());
    let mut detail_buffer = vec![0usize; word_count];
    let detail = detail_buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    unsafe {
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
    }
    let mut device_info = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            device_info_set.0,
            &interface,
            Some(detail),
            required_size,
            None,
            Some(&mut device_info),
        )
    }
    .ok()?;

    Some((device_info_set, device_info))
}

fn device_instance_id(device_info_set: HDEVINFO, device_info: &SP_DEVINFO_DATA) -> Option<String> {
    let mut required_size = 0;
    let _ = unsafe {
        SetupDiGetDeviceInstanceIdW(device_info_set, device_info, None, Some(&mut required_size))
    };
    if required_size == 0 {
        return None;
    }

    let mut value = vec![0u16; required_size as usize];
    unsafe {
        SetupDiGetDeviceInstanceIdW(
            device_info_set,
            device_info,
            Some(&mut value),
            Some(&mut required_size),
        )
    }
    .ok()?;
    Some(wide_string(&value[..required_size as usize]))
}

fn monitor_edid(device_info_set: HDEVINFO, device_info: &SP_DEVINFO_DATA) -> Option<Vec<u8>> {
    let registry_key = RegistryKey(
        unsafe {
            SetupDiOpenDevRegKey(
                device_info_set,
                device_info,
                DICS_FLAG_GLOBAL.0,
                0,
                DIREG_DEV,
                KEY_READ.0,
            )
        }
        .ok()?,
    );
    let mut value_type = REG_VALUE_TYPE::default();
    let mut byte_count = 0;
    if unsafe {
        RegQueryValueExW(
            registry_key.0,
            w!("EDID"),
            None,
            Some(&mut value_type),
            None,
            Some(&mut byte_count),
        )
    } != ERROR_SUCCESS
        || value_type != REG_BINARY
        || byte_count == 0
    {
        return None;
    }

    let mut edid = vec![0u8; byte_count as usize];
    if unsafe {
        RegQueryValueExW(
            registry_key.0,
            w!("EDID"),
            None,
            Some(&mut value_type),
            Some(edid.as_mut_ptr()),
            Some(&mut byte_count),
        )
    } != ERROR_SUCCESS
    {
        return None;
    }
    edid.truncate(byte_count as usize);
    Some(edid)
}

fn sunshine_device_id_payload(
    monitor_device_path: &str,
    identity: Option<&MonitorIdentity>,
) -> Vec<u8> {
    if let Some(identity) = identity
        && !identity.instance_id.is_empty()
        && !identity.edid.is_empty()
        && let Some((stable_prefix, stable_suffix)) =
            stable_instance_id_parts(&identity.instance_id)
    {
        let mut payload = identity.edid.clone();
        append_utf16le(&mut payload, stable_prefix);
        append_utf16le(&mut payload, stable_suffix);
        return payload;
    }

    utf16le_bytes(monitor_device_path)
}

fn stable_instance_id_parts(instance_id: &str) -> Option<(&str, &str)> {
    let mut separators = instance_id.match_indices('&').map(|(index, _)| index);
    separators.next()?;
    let unstable_part = separators.next()?;
    let semi_stable_part = separators.next()?;
    Some((
        &instance_id[..unstable_part],
        &instance_id[semi_stable_part..],
    ))
}

fn utf16le_bytes(value: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(value.encode_utf16().count() * size_of::<u16>());
    append_utf16le(&mut bytes, value);
    bytes
}

fn append_utf16le(target: &mut Vec<u8>, value: &str) {
    for word in value.encode_utf16() {
        target.extend_from_slice(&word.to_le_bytes());
    }
}

struct AlgorithmProvider(BCRYPT_ALG_HANDLE);

impl Drop for AlgorithmProvider {
    fn drop(&mut self) {
        let _ = unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}

fn sunshine_display_id(payload: &[u8]) -> Option<String> {
    if payload.is_empty() {
        return None;
    }

    let mut namespaced_payload = Vec::with_capacity(16 + payload.len());
    namespaced_payload.resize(16, 0);
    namespaced_payload.extend_from_slice(payload);

    let mut handle = BCRYPT_ALG_HANDLE(std::ptr::null_mut());
    if unsafe {
        BCryptOpenAlgorithmProvider(
            &mut handle,
            BCRYPT_SHA1_ALGORITHM,
            PCWSTR::null(),
            Default::default(),
        )
    }
    .is_err()
    {
        return None;
    }
    let provider = AlgorithmProvider(handle);
    let mut digest = [0u8; 20];
    if unsafe { BCryptHash(provider.0, None, &namespaced_payload, &mut digest) }.is_err() {
        return None;
    }

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&digest[..16]);
    uuid[6] = (uuid[6] & 0x0f) | 0x50;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    Some(format!(
        "{{{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15],
    ))
}

fn edid_dimensions_mm(edid: &[u8]) -> Option<(f64, f64)> {
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if edid.len() < 128 || edid[..8] != HEADER {
        return None;
    }

    for offset in (54..=108).step_by(18) {
        let descriptor = &edid[offset..offset + 18];
        if descriptor[0] == 0 && descriptor[1] == 0 {
            continue;
        }
        let width = u16::from(descriptor[12]) | (u16::from(descriptor[14] & 0xf0) << 4);
        let height = u16::from(descriptor[13]) | (u16::from(descriptor[14] & 0x0f) << 8);
        if width > 0 && height > 0 {
            return Some((f64::from(width), f64::from(height)));
        }
    }

    let width_cm = edid[21];
    let height_cm = edid[22];
    (width_cm > 0 && height_cm > 0)
        .then_some((f64::from(width_cm) * 10.0, f64::from(height_cm) * 10.0))
}

fn adapter_name(adapter_id: windows::Win32::Foundation::LUID) -> Result<String, DisplayError> {
    let mut packet = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: adapter_id,
            id: 0,
        },
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
    if result != 0 {
        return Err(win32_error(
            "DisplayConfigGetDeviceInfo(adapter)",
            result as u32,
        ));
    }
    Ok(wide_string(&packet.adapterDevicePath))
}

fn is_sbms_adapter(adapter: &str) -> bool {
    let adapter = adapter.to_ascii_lowercase();
    adapter.contains(r"swd#sbms#virtualdisplay-01")
        || adapter.contains(r"swd\sbms\virtualdisplay-01")
}

fn device_name(
    info_type: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter_id: windows::Win32::Foundation::LUID,
    id: u32,
) -> Result<String, DisplayError> {
    let mut packet = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: info_type,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: adapter_id,
            id,
        },
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
    if result != 0 {
        return Err(win32_error(
            "DisplayConfigGetDeviceInfo(source)",
            result as u32,
        ));
    }
    Ok(wide_string(&packet.viewGdiDeviceName))
}

fn target_name(
    adapter_id: windows::Win32::Foundation::LUID,
    id: u32,
) -> Result<DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayError> {
    let mut packet = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: adapter_id,
            id,
        },
        ..Default::default()
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
    if result != 0 {
        return Err(win32_error(
            "DisplayConfigGetDeviceInfo(target)",
            result as u32,
        ));
    }
    Ok(packet)
}

fn wide_string(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

fn win32_error(operation: &str, code: u32) -> DisplayError {
    DisplayError::Failure(format!("{operation} failed with Win32 error {code}"))
}

#[cfg(test)]
mod tests {
    use super::{
        Display, MonitorIdentity, edid_dimensions_mm, stable_instance_id_parts,
        sunshine_device_id_payload, sunshine_display_id, unique_physical_display, utf16le_bytes,
    };
    use crate::geometry::Rotation;
    use windows::Win32::Foundation::RECT;

    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

    fn edid() -> Vec<u8> {
        let mut value = vec![0u8; 128];
        value[..8].copy_from_slice(&HEADER);
        value
    }

    #[test]
    fn driver_target_identity_preserves_sparse_slots_and_matches_the_whole_luid() {
        use crate::session_gate::ConnectorIdentity;
        use windows::Win32::Foundation::LUID;
        let adapter = LUID {
            LowPart: 12,
            HighPart: -3,
        };
        let identities = [
            ConnectorIdentity {
                connector_index: 5,
                adapter_low: 12,
                adapter_high: -3,
                target_id: 256,
            },
            ConnectorIdentity {
                connector_index: 1,
                adapter_low: 12,
                adapter_high: -3,
                target_id: 17,
            },
        ];
        assert_eq!(
            super::connector_for_target(&identities, adapter, 256).unwrap(),
            5
        );
        assert_eq!(
            super::connector_for_target(&identities, adapter, 17).unwrap(),
            1
        );
        assert!(
            super::connector_for_target(
                &identities,
                LUID {
                    LowPart: 12,
                    HighPart: 4
                },
                256
            )
            .unwrap_err()
            .is_identity_pending()
        );
        assert!(
            super::connector_for_target(&identities, adapter, 5)
                .unwrap_err()
                .is_identity_pending()
        );
    }

    fn display(id: &str, device_name: &str, virtual_display: bool) -> Display {
        Display {
            id: id.into(),
            source: Default::default(),
            target_adapter_luid: Default::default(),
            connector_index: 0,
            sunshine_id: None,
            name: id.into(),
            device_name: device_name.into(),
            rect: RECT::default(),
            native_width: 1920,
            native_height: 1080,
            physical_width_mm: None,
            physical_height_mm: None,
            maximum_refresh_millihz: None,
            rotation: Rotation::Deg0,
            refresh_numerator: 60,
            refresh_denominator: 1,
            primary: false,
            virtual_display,
        }
    }

    #[test]
    fn topology_restore_distinguishes_layout_changes_from_modes_and_preserves_portrait_geometry() {
        let mut saved = display("physical", r"\\.\DISPLAY1", false);
        saved.rotation = Rotation::Deg90;
        saved.refresh_numerator = 240;
        saved.rect = RECT {
            left: 2560,
            top: -1116,
            right: 4000,
            bottom: 1444,
        };
        let mut mode = windows::Win32::Graphics::Gdi::DEVMODEW {
            dmPelsWidth: 1440,
            dmPelsHeight: 2560,
            dmDisplayFrequency: 240,
            ..Default::default()
        };
        super::prepare_topology_mode(&mut mode, &saved);
        assert_eq!(super::desktop_geometry(&mode), (saved.rect, saved.rotation));
        assert!(
            mode.dmFields
                .contains(super::DM_DISPLAYORIENTATION | super::DM_POSITION)
        );
        for rotation in [Rotation::Deg0, Rotation::Deg90, Rotation::Deg270] {
            assert_eq!(
                super::display_mode_matches(&mode, 1440, 2560, 240, rotation),
                rotation == saved.rotation
            );
        }
        for change in ["position", "rate", "size", "orientation"] {
            let mut actual = saved.clone();
            match change {
                "position" => {
                    actual.rect.left += 2832;
                    actual.rect.right += 2832;
                    actual.refresh_numerator = 240_000;
                    actual.refresh_denominator = 1000;
                }
                "rate" => {
                    actual.refresh_numerator = 239_760;
                    actual.refresh_denominator = 1000;
                }
                "size" => actual.rect.right = 5000,
                _ => actual.rotation = Rotation::Deg180,
            }
            assert_eq!(
                super::same_desktop_mode(&saved, &actual),
                change == "position",
                "{change}"
            );
        }
        let actual = saved.clone();
        for primary in [false, true] {
            saved.primary = primary;
            let expected = super::CDS_UPDATEREGISTRY
                | super::CDS_NORESET
                | if primary {
                    super::CDS_SET_PRIMARY
                } else {
                    super::CDS_TYPE(0)
                };
            assert_eq!(super::topology_restore_flags(&saved, &actual), expected);
        }
    }

    #[test]
    fn unique_physical_display_enforces_identity_and_physical_output() {
        let physical = display("physical", r"\\.\DISPLAY1", false);
        assert_eq!(
            unique_physical_display(std::slice::from_ref(&physical), "PHYSICAL")
                .unwrap()
                .id,
            "physical"
        );
        assert!(unique_physical_display(&[], "missing").is_err());
        assert!(
            unique_physical_display(
                &[
                    physical.clone(),
                    display("duplicate", r"\\.\DISPLAY1", false),
                ],
                "physical",
            )
            .is_err()
        );
        assert!(
            unique_physical_display(
                &[
                    display("same", r"\\.\DISPLAY1", false),
                    display("SAME", r"\\.\DISPLAY2", false),
                ],
                "same",
            )
            .is_err()
        );
        assert!(
            unique_physical_display(&[display("virtual", r"\\.\DISPLAY2", true)], "virtual",)
                .is_err()
        );
    }

    #[test]
    fn automatic_refresh_filters_modes_at_the_current_oriented_resolution() {
        let mut current = super::DEVMODEW {
            dmPelsWidth: 1440,
            dmPelsHeight: 2560,
            dmDisplayFrequency: 60,
            ..Default::default()
        };
        current.Anonymous1.Anonymous2.dmDisplayOrientation = super::DMDO_90;
        let maximum = [60, 144, 240]
            .into_iter()
            .filter_map(|refresh_hz| {
                let mut mode = current;
                mode.dmDisplayFrequency = refresh_hz;
                super::compatible_refresh_millihz(&mode, &current, Some(60_000))
            })
            .max();
        assert_eq!(maximum, Some(240_000));

        for change in ["size", "rotation", "interlaced", "default", "range"] {
            let mut mode = current;
            mode.dmDisplayFrequency = 360;
            match change {
                "size" => {
                    mode.dmPelsWidth = 2560;
                    mode.dmPelsHeight = 1440;
                }
                "rotation" => {
                    mode.Anonymous1.Anonymous2.dmDisplayOrientation = super::DMDO_270;
                }
                "interlaced" => mode.Anonymous2.dmDisplayFlags = super::DM_INTERLACED.0,
                "default" => mode.dmDisplayFrequency = 1,
                _ => mode.dmDisplayFrequency = 1001,
            }
            assert_eq!(
                super::compatible_refresh_millihz(&mode, &current, Some(60_000)),
                None,
                "{change}"
            );
        }
    }

    #[test]
    fn automatic_refresh_preserves_precise_current_rate_only_for_the_same_rounded_mode() {
        let current = super::DEVMODEW {
            dmPelsWidth: 1920,
            dmPelsHeight: 1080,
            dmDisplayFrequency: 60,
            ..Default::default()
        };
        assert_eq!(
            super::compatible_refresh_millihz(&current, &current, Some(59_940)),
            Some(59_940)
        );
        let mut faster = current;
        faster.dmDisplayFrequency = 240;
        assert_eq!(
            super::compatible_refresh_millihz(&faster, &current, Some(59_940)),
            Some(240_000)
        );
        assert_eq!(
            super::compatible_refresh_millihz(&faster, &current, Some(239_760)),
            Some(239_760)
        );
        assert_eq!(
            super::compatible_refresh_millihz(&faster, &current, None),
            Some(240_000)
        );
    }

    #[test]
    fn edid_dimensions_use_detailed_timing_then_basic_size_and_reject_missing_data() {
        let mut value = edid();
        value[21] = 52;
        value[22] = 29;
        let descriptor = &mut value[54..72];
        descriptor[0] = 1;
        descriptor[12] = (600u16 & 0xff) as u8;
        descriptor[13] = (340u16 & 0xff) as u8;
        descriptor[14] = ((600u16 >> 8) as u8) << 4 | (340u16 >> 8) as u8;

        assert_eq!(edid_dimensions_mm(&value), Some((600.0, 340.0)));

        let mut value = edid();
        value[21] = 60;
        value[22] = 34;

        assert_eq!(edid_dimensions_mm(&value), Some((600.0, 340.0)));

        assert_eq!(edid_dimensions_mm(&[0; 128]), None);
        assert_eq!(edid_dimensions_mm(&edid()), None);
    }

    #[test]
    fn sunshine_identity_encoding_preserves_compatibility_and_fallback() {
        let identity = MonitorIdentity {
            instance_id: r"DISPLAY\ACR1234\5&10a&0&UID4352".into(),
            edid: vec![0xaa, 0xbb],
        };
        let payload = sunshine_device_id_payload(r"\\?\fallback", Some(&identity));

        let mut expected = vec![0xaa, 0xbb];
        expected.extend_from_slice(&utf16le_bytes(r"DISPLAY\ACR1234\5&10a"));
        expected.extend_from_slice(&utf16le_bytes("&UID4352"));
        assert_eq!(payload, expected);
        assert_eq!(
            stable_instance_id_parts(&identity.instance_id),
            Some((r"DISPLAY\ACR1234\5&10a", "&UID4352"))
        );

        let identity = MonitorIdentity {
            instance_id: r"DISPLAY\ACR1234\5&10a".into(),
            edid: vec![0xaa, 0xbb],
        };

        assert_eq!(
            sunshine_device_id_payload(r"\\?\DISPLAY#SBMS", Some(&identity)),
            utf16le_bytes(r"\\?\DISPLAY#SBMS")
        );

        let payload = utf16le_bytes(r"MONITOR\ABC");

        assert_eq!(
            sunshine_display_id(&payload).as_deref(),
            Some("{b1f86899-5f83-5fa5-97e1-b11b5f9da8ed}")
        );
    }
}
