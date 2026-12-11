use std::error::Error;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{
    AppConfig, ConfigProfileStore, ConfigProfiles, DisplayOverrideStore, DisplayOverrides,
    MAX_CONFIG_PROFILES, ProfileRevision, ReferenceSource,
};
use crate::control::{
    BoundMappingControl, MappingControlCommand, MappingControlResponder, MappingControlResponse,
    TrayInstance, listen_for_config_reload, listen_for_shutdown,
};
use crate::controller::{Controller, ControllerEvent, DisplayOption};
use crate::diagnostics::{self, Level};
use crate::geometry::{
    AspectRatio, DisplayGeometry, PhysicalMeasurement, PixelSize, Rotation, SizingRequest,
    SizingResult, SizingStrategy,
};
use crate::limits::{
    MAX_OUTPUTS, MAX_VIRTUAL_DIMENSION, MILLIMETERS_PER_INCH, valid_physical_millimeters,
};
use crate::mapping::{MappingPlan, MappingRoute};
use crate::network::preferred_lan_ipv4;
use crate::session_gate::VirtualMode;
use crate::win32_flyout;
use crate::win32_tray::{NativeTray, TrayAction, TrayHandle};
use slint::winit_030::winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
slint::include_modules!();

const STREAM_ONLY_ID: &str = "__stream_only__";
const DISPLAY_SETTINGS_URI: &str = "ms-settings:display";
const PROJECT_HOME_URL: &str = "https://github.com/EvanZhu0721/SBMS";
static INTRO_GENERATION: AtomicU64 = AtomicU64::new(0);
static PROFILE_SAVE_GENERATION: AtomicU64 = AtomicU64::new(0);

mod diagnostic_view;
mod geometry_view;
mod gpu;
mod handlers;
mod projection;
mod refresh_notice;
mod state;
mod update_notice;

use diagnostic_view::{open_log_folder, populate_diagnostics};
use geometry_view::*;
use handlers::{
    HandlerState, register_diagnostics_handlers, register_geometry_handlers,
    register_group_handlers, register_lifecycle_handlers, register_profile_handlers,
    register_screen_size_handlers, register_stream_handlers,
};
use projection::{hydrate_group, project_group_telemetry, snapshot_group, update_tab_projection};
use state::{
    GroupDraft, LoadedGroups, SunshineState, ValidatedGroupDraft, ValidatedStreamFields,
    aspect_ratio_from_index, aspect_ratio_option_index, normalize_shared_reference,
    parse_screen_diagonal, parse_stream_refresh_millihz, parse_u32, rotation_from_index,
    rotation_index, rotation_label, set_shared_reference,
};

type ConfigStateRefs<'a> = (
    &'a Arc<Mutex<Vec<GroupDraft>>>,
    &'a Arc<Mutex<usize>>,
    &'a Arc<Mutex<ProfileRevision>>,
    &'a Arc<AtomicBool>,
    &'a Arc<AtomicBool>,
);

#[derive(Clone, Default)]
pub(super) struct CliControlWaiters {
    start: Arc<Mutex<Option<MappingControlResponder>>>,
    stop: Arc<Mutex<Option<MappingControlResponder>>>,
}

impl CliControlWaiters {
    pub(super) fn set_start(&self, responder: MappingControlResponder) {
        *self.start.lock().expect("CLI start responder poisoned") = Some(responder);
    }

    pub(super) fn set_stop(&self, responder: MappingControlResponder) {
        *self.stop.lock().expect("CLI stop responder poisoned") = Some(responder);
    }

    pub(super) fn finish_start(&self, response: MappingControlResponse) {
        if let Some(responder) = self
            .start
            .lock()
            .expect("CLI start responder poisoned")
            .take()
        {
            responder.respond(response);
        }
    }

    pub(super) fn finish_stop(&self, response: MappingControlResponse) {
        if let Some(responder) = self
            .stop
            .lock()
            .expect("CLI stop responder poisoned")
            .take()
        {
            responder.respond(response);
        }
    }
}

fn take_login_start(pending: &AtomicBool, event: &ControllerEvent) -> bool {
    match event {
        ControllerEvent::Displays(_) => pending.swap(false, Ordering::AcqRel),
        ControllerEvent::State { error, .. } if !error.is_empty() => {
            pending.store(false, Ordering::Release);
            false
        }
        _ => false,
    }
}

fn validate_login_displays(
    groups: &[GroupDraft],
    displays: &[DisplayOption],
) -> Result<(), String> {
    for (index, group) in groups.iter().enumerate() {
        if !group.stream_only
            && !group
                .target_id
                .as_ref()
                .is_some_and(|id| displays.iter().any(|d| &d.id == id))
        {
            return Err(format!(
                "Group {}: saved target screen is unavailable",
                index + 1
            ));
        }
        if let Some(ReferenceSource::Display(id)) = &group.reference_source
            && !displays.iter().any(|d| &d.id == id)
        {
            return Err(format!(
                "Group {}: saved reference screen is unavailable",
                index + 1
            ));
        }
        if let Some(ReferenceSource::Display(id)) = &group.reference_source
            && groups
                .iter()
                .any(|target| !target.stream_only && target.target_id.as_ref() == Some(id))
        {
            return Err("The reference screen is also selected as an output target".into());
        }
    }
    Ok(())
}

pub fn run_host(_instance: TrayInstance, open_on_start: bool) -> Result<(), Box<dyn Error>> {
    // Read before publishing the host window: a manual launcher releases its
    // marker as soon as that window becomes discoverable.
    let login_start = crate::launch_broker::is_logon_startup(open_on_start)?;
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(|attributes| {
            refresh_notice::window_attributes(
                attributes
                    .with_transparent(false)
                    .with_skip_taskbar(true)
                    .with_corner_preference(CornerPreference::Round),
            )
        })
        .select()?;

    listen_for_shutdown(|| {
        diagnostics::log(
            Level::Info,
            "tray",
            "external-shutdown",
            None,
            "shutdown signal received",
        );
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    })?;
    // Bind before creating the native host window so CLI callers that wait for
    // the window can immediately connect to the control channel.
    let bound_mapping_control = BoundMappingControl::bind()?;
    let flyout = QuickAccess::new()?;
    let auto_map_on_login = ConfigProfileStore::default_store()
        .and_then(|store| store.list())
        .map(|profiles| profiles.auto_map_on_login)
        .unwrap_or(false);
    flyout.set_auto_map_on_login(auto_map_on_login);
    let pending_login_start = Arc::new(AtomicBool::new(login_start && auto_map_on_login));
    // Each tray host may play the intro only on its first panel open.
    let intro_pending = Arc::new(AtomicBool::new(
        !ConfigProfileStore::default_store()
            .and_then(|store| store.list())
            .map(|profiles| profiles.launch_intro_disabled)
            .unwrap_or(false),
    ));
    flyout.set_max_group_count(MAX_OUTPUTS as i32);
    let loaded = load_group_config(&flyout);
    let override_store = DisplayOverrideStore::default_store()?;
    let override_outcome = override_store.load()?;
    let override_save_blocked = override_outcome.warning.is_some();
    if let Some(warning) = &override_outcome.warning {
        flyout.set_screen_size_error(warning.as_str().into());
    }
    flyout.set_screen_size_save_blocked(override_save_blocked);
    let display_overrides = Arc::new(Mutex::new(override_outcome.overrides));
    let displays = Arc::new(Mutex::new(Vec::<DisplayOption>::new()));
    let groups = Arc::new(Mutex::new(loaded.groups));
    let active_group = Arc::new(Mutex::new(loaded.active));
    let profile_revision = Arc::new(Mutex::new(loaded.profile));
    update_tab_projection(
        &flyout,
        &groups.lock().expect("group drafts poisoned"),
        loaded.active,
    );

    let flyout_weak = flyout.as_weak();
    let tray_intro_pending = intro_pending.clone();
    let tray = NativeTray::new(move |action| {
        let flyout_weak = flyout_weak.clone();
        let intro_pending = tray_intro_pending.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || match action {
            TrayAction::Toggle => {
                if let Some(flyout) = flyout_weak.upgrade() {
                    if flyout.window().is_visible() {
                        flyout.invoke_dismiss();
                    } else {
                        let play_intro = intro_pending.swap(false, Ordering::AcqRel);
                        show_flyout(&flyout, play_intro);
                    }
                }
            }
            TrayAction::Open => {
                if let Some(flyout) = flyout_weak.upgrade() {
                    let play_intro = intro_pending.swap(false, Ordering::AcqRel);
                    show_flyout(&flyout, play_intro);
                }
            }
            TrayAction::LayoutChanged => {
                if let Some(flyout) = flyout_weak.upgrade()
                    && flyout.window().is_visible()
                {
                    win32_flyout::position(flyout.window());
                    flyout.window().request_redraw();
                }
            }
            TrayAction::Quit => {
                diagnostics::log(Level::Info, "tray", "action", None, "quit");
                let _ = slint::quit_event_loop();
            }
        }) {
            diagnostics::log(
                Level::Warn,
                "tray",
                "action-dispatch",
                None,
                error.to_string(),
            );
        }
    })?;
    let tray_handle = tray.handle();

    let ui = flyout.as_weak();
    let error_revision = Arc::new(AtomicU64::new(0));
    let pending_config_reload = Arc::new(AtomicBool::new(false));
    let pending_profile_restart = Arc::new(AtomicBool::new(false));
    {
        let ui = flyout.as_weak();
        let displays = displays.clone();
        let display_overrides = display_overrides.clone();
        let groups = groups.clone();
        let active_group = active_group.clone();
        let profile_revision = profile_revision.clone();
        let pending = pending_config_reload.clone();
        let error_revision = error_revision.clone();
        let tray = tray_handle.clone();
        listen_for_config_reload(move || {
            let ui = ui.clone();
            let displays = displays.clone();
            let display_overrides = display_overrides.clone();
            let groups = groups.clone();
            let active_group = active_group.clone();
            let profile_revision = profile_revision.clone();
            let pending = pending.clone();
            let error_revision = error_revision.clone();
            let tray = tray.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                if ui.get_running() || ui.get_busy() {
                    pending.store(true, Ordering::Release);
                    diagnostics::log(
                        Level::Info,
                        "config",
                        "reload-deferred",
                        None,
                        "config reload deferred until the active mapping stops",
                    );
                    return;
                }
                reload_display_overrides(&ui, &displays, &display_overrides);
                apply_config_reload(
                    &ui,
                    &tray,
                    &displays,
                    &groups,
                    &active_group,
                    &profile_revision,
                    &error_revision,
                );
            });
        })?;
    }
    apply_config_reload(
        &flyout,
        &tray_handle,
        &displays,
        &groups,
        &active_group,
        &profile_revision,
        &error_revision,
    );
    let cli_waiters = CliControlWaiters::default();
    let event_cli_waiters = cli_waiters.clone();
    let event_pending_login_start = pending_login_start.clone();
    let event_error_revision = error_revision.clone();
    let event_displays = displays.clone();
    let event_groups = groups.clone();
    let event_active_group = active_group.clone();
    let event_display_overrides = display_overrides.clone();
    let event_profile_revision = profile_revision.clone();
    let event_pending_config_reload = pending_config_reload.clone();
    let event_pending_profile_restart = pending_profile_restart.clone();
    let event_tray = tray_handle.clone();
    let refresh_notices = Arc::new(Mutex::new(Vec::<slint::Weak<RefreshNoticeWindow>>::new()));
    let event_refresh_notices = refresh_notices.clone();
    let controller = Controller::spawn(move |event| {
        // Read the current target position/rate on the controller thread, after
        // startup has presented its first frame and settled the display layout.
        let notice = match &event {
            ControllerEvent::GroupReady(info) => refresh_notice_data(info),
            _ => None,
        };
        let is_displays_event = matches!(&event, ControllerEvent::Displays(_));
        let state_outcome = match &event {
            ControllerEvent::State {
                running,
                busy,
                detail,
                error,
                ..
            } if !busy => Some((*running, detail.clone(), error.clone())),
            _ => None,
        };
        let refresh_notices = event_refresh_notices.clone();
        let hide_notices = matches!(
            &event,
            ControllerEvent::State { running: false, .. }
                | ControllerEvent::State {
                    state: "Stopping",
                    ..
                }
        );
        let cli_waiters = event_cli_waiters.clone();
        let pending_login_start = event_pending_login_start.clone();
        let ui = ui.clone();
        let tray = event_tray.clone();
        let error_revision = event_error_revision.clone();
        let displays = event_displays.clone();
        let groups = event_groups.clone();
        let active_group = event_active_group.clone();
        let display_overrides = event_display_overrides.clone();
        let profile_revision = event_profile_revision.clone();
        let pending_config_reload = event_pending_config_reload.clone();
        let pending_profile_restart = event_pending_profile_restart.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                let auto_start = take_login_start(&pending_login_start, &event);
                // UI hydration may select a different available screen for manual
                // editing. Automatic startup must never save or use that fallback.
                let login_displays = if auto_start && let ControllerEvent::Displays(found) = &event
                {
                    validate_login_displays(&groups.lock().expect("group drafts poisoned"), found)
                } else {
                    Ok(())
                };
                apply_event(
                    &ui,
                    tray,
                    &error_revision,
                    (&displays, &display_overrides),
                    (
                        &groups,
                        &active_group,
                        &profile_revision,
                        &pending_config_reload,
                        &pending_profile_restart,
                    ),
                    event,
                );
                if hide_notices {
                    for notice in refresh_notices
                        .lock()
                        .expect("refresh notices poisoned")
                        .drain(..)
                    {
                        if let Some(notice) = notice.upgrade() {
                            refresh_notice::dismiss(&notice);
                        }
                    }
                } else if ui.get_running()
                    && let Some((virtual_rate, target_rate, rect)) = notice
                {
                    match refresh_notice::show(virtual_rate, target_rate, rect) {
                        Ok(notice) => refresh_notices
                            .lock()
                            .expect("refresh notices poisoned")
                            .push(notice),
                        Err(error) => diagnostics::log(
                            Level::Warn,
                            "ui",
                            "refresh-notice",
                            None,
                            error.to_string(),
                        ),
                    }
                }
                if auto_start
                    && !ui.get_geometry_save_blocked()
                    && !ui.get_running()
                    && !ui.get_busy()
                {
                    match login_displays {
                        Ok(()) => ui.invoke_start_refreshed(),
                        Err(error) => {
                            ui.set_error_text(error.into());
                            ui.set_state_detail("Login mapping needs attention".into());
                        }
                    }
                }
                if is_displays_event && !ui.get_busy() && !ui.get_running() {
                    cli_waiters.finish_start(MappingControlResponse::Failed {
                        message: current_ui_error(&ui, "Mapping plan needs attention"),
                    });
                }
                if let Some((running, detail, error)) = state_outcome {
                    if running {
                        let count = groups.lock().expect("group drafts poisoned").len();
                        cli_waiters.finish_start(MappingControlResponse::Started { groups: count });
                    } else {
                        let start_message = if !error.is_empty() {
                            error.clone()
                        } else if !detail.is_empty() {
                            detail
                        } else {
                            "Couldn’t start mapping".into()
                        };
                        cli_waiters.finish_start(MappingControlResponse::Failed {
                            message: start_message,
                        });
                        if error.is_empty() {
                            cli_waiters.finish_stop(MappingControlResponse::Stopped);
                        } else {
                            cli_waiters
                                .finish_stop(MappingControlResponse::Failed { message: error });
                        }
                    }
                }
            }
        });
    });
    let sender = controller.sender();

    let handler_state = HandlerState::new(
        tray_handle.clone(),
        displays.clone(),
        groups.clone(),
        active_group.clone(),
        display_overrides.clone(),
        profile_revision.clone(),
    );
    register_lifecycle_handlers(
        &flyout,
        &sender,
        &handler_state,
        &error_revision,
        &cli_waiters,
    );
    let _mapping_control = {
        let ui = flyout.as_weak();
        let sender = sender.clone();
        let tray = tray_handle.clone();
        let displays = displays.clone();
        let display_overrides = display_overrides.clone();
        let groups = groups.clone();
        let active_group = active_group.clone();
        let profile_revision = profile_revision.clone();
        let error_revision = error_revision.clone();
        let cli_waiters = cli_waiters.clone();
        let pending_login_start = pending_login_start.clone();
        bound_mapping_control.start(move |command, responder| {
            let ui = ui.clone();
            let sender = sender.clone();
            let tray = tray.clone();
            let displays = displays.clone();
            let display_overrides = display_overrides.clone();
            let groups = groups.clone();
            let active_group = active_group.clone();
            let profile_revision = profile_revision.clone();
            let error_revision = error_revision.clone();
            let cli_waiters = cli_waiters.clone();
            let pending_login_start = pending_login_start.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                pending_login_start.store(false, Ordering::Release);
                match command {
                    MappingControlCommand::Start => {
                        if ui.get_running() && !ui.get_busy() {
                            let count = groups.lock().expect("group drafts poisoned").len();
                            responder
                                .respond(MappingControlResponse::AlreadyRunning { groups: count });
                            return;
                        }
                        if ui.get_busy() || ui.get_start_refresh_pending() {
                            responder.respond(MappingControlResponse::Failed {
                                message: "SBMS is currently busy changing mapping state".into(),
                            });
                            return;
                        }
                        reload_display_overrides(&ui, &displays, &display_overrides);
                        if ui.get_screen_size_save_blocked() {
                            let error = ui.get_screen_size_error().to_string();
                            responder.respond(MappingControlResponse::Failed {
                                message: if error.is_empty() {
                                    "Display overrides file is invalid".into()
                                } else {
                                    error
                                },
                            });
                            return;
                        }
                        let reloaded = apply_config_reload(
                            &ui,
                            &tray,
                            &displays,
                            &groups,
                            &active_group,
                            &profile_revision,
                            &error_revision,
                        );
                        if !reloaded || ui.get_geometry_save_blocked() {
                            responder.respond(MappingControlResponse::Failed {
                                message: current_ui_error(&ui, "Configuration reload failed"),
                            });
                            return;
                        }
                        cli_waiters.set_start(responder);
                        ui.set_start_refresh_pending(true);
                        ui.set_busy(true);
                        ui.set_state("Starting".into());
                        ui.set_state_detail("Reading display information…".into());
                        ui.set_error_text("".into());
                        sender.refresh();
                    }
                    MappingControlCommand::Stop => {
                        if !ui.get_running() && !ui.get_busy() && !ui.get_start_refresh_pending() {
                            responder.respond(MappingControlResponse::NotRunning);
                            return;
                        }
                        if ui.get_start_refresh_pending() && !ui.get_running() {
                            ui.invoke_stop();
                            responder.respond(MappingControlResponse::Stopped);
                            return;
                        }
                        cli_waiters.set_stop(responder);
                        ui.invoke_stop();
                    }
                }
            });
        })?
    };
    {
        let ui = flyout.as_weak();
        flyout.on_set_auto_map_on_login(move |enabled| {
            let Some(ui) = ui.upgrade() else {
                return;
            };
            match ConfigProfileStore::default_store()
                .and_then(|store| store.set_auto_map_on_login(enabled))
            {
                Ok(()) => ui.set_auto_map_on_login(enabled),
                Err(error) => {
                    ui.set_error_text(format!("Couldn’t save login preference: {error}").into())
                }
            }
        });
    }
    register_geometry_handlers(&flyout, &handler_state);
    register_stream_handlers(&flyout, &handler_state);
    register_screen_size_handlers(&flyout, &sender, &handler_state, &override_store);
    register_group_handlers(&flyout, &handler_state);
    register_diagnostics_handlers(&flyout);
    register_profile_handlers(
        &flyout,
        &sender,
        &handler_state,
        &error_revision,
        &pending_config_reload,
        &pending_profile_restart,
    );
    {
        let flyout_weak = flyout.as_weak();
        let intro_pending = intro_pending.clone();
        flyout.on_disable_launch_intro(move || {
            INTRO_GENERATION.fetch_add(1, Ordering::AcqRel);
            intro_pending.store(false, Ordering::Release);
            let Some(ui) = flyout_weak.upgrade() else {
                return;
            };
            ui.set_intro_active(false);
            if let Err(error) = ConfigProfileStore::default_store()
                .and_then(|store| store.set_launch_intro_disabled(true))
            {
                diagnostics::log(
                    Level::Warn,
                    "ui",
                    "disable-launch-intro",
                    None,
                    error.to_string(),
                );
                ui.set_error_text(
                    format!("Couldn’t save the launch logo preference: {error}").into(),
                );
            }
        });
    }
    {
        let flyout_weak = flyout.as_weak();
        flyout.on_open_project_home(move || {
            if let Err(error) = open_project_home() {
                diagnostics::log(Level::Warn, "ui", "open-project-home", None, error.as_str());
                if let Some(ui) = flyout_weak.upgrade() {
                    ui.set_error_text(error.into());
                }
            }
        });
    }
    {
        let flyout_weak = flyout.as_weak();
        flyout.on_open_profile_directory(move || {
            if let Err(error) = open_profile_directory() {
                diagnostics::log(
                    Level::Warn,
                    "ui",
                    "open-profile-directory",
                    None,
                    error.as_str(),
                );
                if let Some(ui) = flyout_weak.upgrade() {
                    ui.set_error_text(error.into());
                }
            }
        });
    }

    // Keep update failures separate from mapping state and its error indicator.
    let _updates = update_notice::start(&flyout, tray_handle).map_err(|error| {
        diagnostics::log(Level::Warn, "update", "startup", None, error.to_string());
    });
    sender.refresh();
    if open_on_start {
        let play_intro = intro_pending.swap(false, Ordering::AcqRel);
        show_flyout(&flyout, play_intro);
    }
    diagnostics::log(
        Level::Info,
        "tray",
        "event-loop-start",
        None,
        "Slint event loop started",
    );
    // The tray host is a native Win32 window, so Slint cannot count it when deciding
    // whether the app is still alive. Only the explicit tray Exit action should quit.
    let event_loop_result = slint::run_event_loop_until_quit();
    // Detach UI-owned popups before waiting for the renderer's window thread.
    for notice in refresh_notices
        .lock()
        .expect("refresh notices poisoned")
        .drain(..)
    {
        if let Some(notice) = notice.upgrade() {
            refresh_notice::dismiss(&notice);
        }
    }
    // Release native resources before logging or waiting for mapping cleanup.
    win32_flyout::stop_observing_outside_clicks();
    drop(tray);
    diagnostics::log(
        Level::Info,
        "tray",
        "event-loop-stop",
        None,
        "Slint event loop stopped",
    );
    if event_loop_result.is_ok() {
        let displays = displays.lock().expect("display metadata poisoned");
        let mut groups = groups.lock().expect("group drafts poisoned");
        let active = *active_group.lock().expect("active group poisoned");
        snapshot_group(&flyout, &displays, &mut groups, active);
        persist_groups(&flyout, &groups, active, &profile_revision);
    }
    controller.shutdown();
    event_loop_result?;
    Ok(())
}

fn refresh_rates_differ(virtual_millihz: u32, target_millihz: u32) -> bool {
    // Windows commonly reports the same nominal rate as 59.94 and 60 Hz.
    (virtual_millihz + 500) / 1_000 != (target_millihz + 500) / 1_000
}

fn refresh_notice_data(
    info: &crate::mapping::MappingGroupInfo,
) -> Option<(u32, u32, windows::Win32::Foundation::RECT)> {
    let MappingRoute::Mirror { target } = &info.route else {
        return None;
    };
    let target = match crate::display::active_display_topology()
        .and_then(|displays| crate::display::unique_physical_display(&displays, target))
    {
        Ok(target) => target,
        Err(error) => {
            diagnostics::log(Level::Warn, "ui", "refresh-notice", None, error.to_string());
            return None;
        }
    };
    let virtual_rate = (u64::from(info.mode.refresh_numerator) * 1_000)
        .checked_div(u64::from(info.mode.refresh_denominator))? as u32;
    let target_rate = (u64::from(target.refresh_numerator) * 1_000)
        .checked_div(u64::from(target.refresh_denominator))? as u32;
    let differs = refresh_rates_differ(virtual_rate, target_rate);
    diagnostics::log(
        Level::Debug,
        "ui",
        "refresh-notice",
        None,
        format!(
            "group={} virtual_millihz={virtual_rate} target_millihz={target_rate} show={differs} rect={:?}",
            info.id, target.rect
        ),
    );
    differs.then_some((virtual_rate, target_rate, target.rect))
}

fn active_after_removal(current: usize, removed: usize, remaining: usize) -> usize {
    debug_assert!(remaining > 0);
    if removed < current {
        current - 1
    } else if removed == current {
        current.min(remaining - 1)
    } else {
        current
    }
}

fn new_group_draft(id: u32, groups: &[GroupDraft], displays: &[DisplayOption]) -> GroupDraft {
    let mut group = GroupDraft::new(id);
    if let Some(shared) = groups.first() {
        group.reference_source = shared.reference_source.clone();
        group.reference_geometry = shared
            .reference_geometry
            .or(shared.sizing.map(|request| request.reference));
    }
    group.target_id = displays
        .iter()
        .find(|display| {
            group.reference_source.as_ref() != Some(&ReferenceSource::Display(display.id.clone()))
                && !groups.iter().any(|group| {
                    !group.stream_only && group.target_id.as_deref() == Some(display.id.as_str())
                })
        })
        .map(|display| display.id.clone());
    group.stream_only = group.target_id.is_none();
    group
}

fn apply_event(
    ui: &QuickAccess,
    tray: TrayHandle,
    error_revision: &Arc<AtomicU64>,
    display_state: (
        &Arc<Mutex<Vec<DisplayOption>>>,
        &Arc<Mutex<DisplayOverrides>>,
    ),
    config_state: ConfigStateRefs<'_>,
    event: ControllerEvent,
) {
    let (display_metadata, display_overrides) = display_state;
    let (
        group_state,
        active_group,
        profile_revision,
        pending_config_reload,
        pending_profile_restart,
    ) = config_state;
    match event {
        ControllerEvent::Displays(mut displays) => {
            // Check the user's original selections before hydration can fill defaults.
            let pending_start = ui.get_start_refresh_pending().then(|| {
                validate_login_displays(
                    &group_state.lock().expect("group drafts poisoned"),
                    &displays,
                )
            });
            let geometry_edit = (ui.get_page() == QuickAccessPage::Geometry).then(|| {
                (
                    ui.get_reference_width(),
                    ui.get_reference_height(),
                    ui.get_reference_diagonal(),
                    ui.get_reference_aspect_ratio(),
                    ui.get_reference_rotation(),
                    ui.get_sizing_strategy(),
                )
            });
            let stream_edit = (ui.get_page() == QuickAccessPage::Stream).then(|| {
                (
                    ui.get_stream_width(),
                    ui.get_stream_height(),
                    ui.get_stream_diagonal(),
                    ui.get_stream_refresh(),
                    ui.get_stream_aspect_ratio_index(),
                    ui.get_stream_rotation(),
                )
            });
            apply_display_overrides(
                &mut displays,
                &display_overrides
                    .lock()
                    .expect("display overrides poisoned"),
            );
            let mut groups = group_state.lock().expect("group drafts poisoned");
            let active = *active_group.lock().expect("active group poisoned");
            if displays.is_empty()
                && let Some(group) = groups.get_mut(active)
                && group.target_id.is_none()
            {
                group.stream_only = true;
            }
            refresh_group_sizing(&mut groups, &displays);
            refresh_group_tab_details(&mut groups, &displays);
            hydrate_group(ui, &tray, &displays, &groups, active);
            if groups.get(active).is_some_and(|group| {
                (!group.stream_only && group.target_id.is_none())
                    || group.reference_source.is_none()
            }) {
                // Capture only missing initial selections; saved unavailable IDs
                // must stay unavailable, and editor drafts are restored below.
                snapshot_group(ui, &displays, &mut groups, active);
                hydrate_group(ui, &tray, &displays, &groups, active);
            }
            if let Some((width, height, diagonal, aspect, rotation, strategy)) = geometry_edit {
                ui.set_reference_width(width);
                ui.set_reference_height(height);
                ui.set_reference_diagonal(diagonal);
                ui.set_reference_aspect_ratio(aspect);
                ui.set_reference_rotation(rotation);
                ui.set_sizing_strategy(strategy);
                update_geometry_preview(ui, &displays);
            }
            if let Some((width, height, diagonal, refresh, aspect, rotation)) = stream_edit {
                ui.set_stream_width(width);
                ui.set_stream_height(height);
                ui.set_stream_diagonal(diagonal);
                ui.set_stream_refresh(refresh);
                ui.set_stream_aspect_ratio_index(aspect);
                ui.set_stream_rotation(rotation);
                update_stream_suggestions(ui);
                update_reference_action(ui, &displays);
                validate_stream_fields(ui, &displays);
            }
            if !ui.get_restart_available() {
                ui.set_error_text("".into());
                if !ui.get_running() && !ui.get_busy() {
                    ui.set_state("Stopped".into());
                    ui.set_state_detail(
                        if displays.is_empty() {
                            "Configure a stream-only screen to start"
                        } else {
                            "Choose a target screen to start"
                        }
                        .into(),
                    );
                }
            }
            if ui.get_page() == QuickAccessPage::ScreenSize {
                populate_screen_size_page(ui, &displays, true);
            }
            *display_metadata.lock().expect("display metadata poisoned") = displays;
            drop(groups);
            if let Some(result) = pending_start {
                cancel_start_refresh(ui);
                match result {
                    Ok(()) => ui.invoke_start_refreshed(),
                    Err(error) => {
                        ui.set_error_text(error.into());
                        ui.set_state_detail("Mapping plan needs attention".into());
                    }
                }
            }
        }
        ControllerEvent::GroupReady(info) => {
            let mut groups = group_state.lock().expect("group drafts poisoned");
            if let Some(group) = groups.iter_mut().find(|group| group.id == info.id) {
                group.telemetry.sunshine_id = info.sunshine_id.filter(|id| is_guid(id));
                group.telemetry.sunshine_state = if !matches!(info.route, MappingRoute::StreamOnly)
                {
                    SunshineState::Unavailable
                } else if group.telemetry.sunshine_id.is_some() {
                    SunshineState::Starting
                } else {
                    SunshineState::Failed {
                        reason: "Windows did not provide a valid display ID for Sunshine.".into(),
                        retry_token: None,
                    }
                };
            }
            let active = *active_group.lock().expect("active group poisoned");
            project_group_telemetry(ui, &tray, &groups, active);
        }
        ControllerEvent::Gpu { id, name } => {
            let mut groups = group_state.lock().expect("group drafts poisoned");
            if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                group.telemetry.gpu_name = name;
            }
            let active = *active_group.lock().expect("active group poisoned");
            project_group_telemetry(ui, &tray, &groups, active);
        }
        ControllerEvent::Fps { id, fps } => {
            let mut groups = group_state.lock().expect("group drafts poisoned");
            if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                group.telemetry.fps = fps;
            }
            let active = *active_group.lock().expect("active group poisoned");
            project_group_telemetry(ui, &tray, &groups, active);
        }
        ControllerEvent::Sunshine {
            id,
            display_id,
            port,
            error,
            retry_token,
            ..
        } => {
            let mut groups = group_state.lock().expect("group drafts poisoned");
            let Some(group) = groups.iter_mut().find(|group| {
                group.id == id
                    && group.stream_only
                    && group.telemetry.sunshine_id.as_deref() == Some(display_id.as_str())
            }) else {
                return;
            };
            group.telemetry.sunshine_state = match (error, port) {
                (Some(reason), _) => SunshineState::Failed {
                    reason,
                    retry_token,
                },
                (None, Some(port)) => SunshineState::Ready(port),
                (None, None) => SunshineState::Starting,
            };
            let active = *active_group.lock().expect("active group poisoned");
            project_group_telemetry(ui, &tray, &groups, active);
        }
        ControllerEvent::State {
            state,
            detail,
            running,
            busy,
            error,
            restart_available,
        } => {
            let revision = error_revision.fetch_add(1, Ordering::Relaxed) + 1;
            if !error.is_empty() || running {
                ui.set_start_refresh_pending(false);
            }
            ui.set_state(state.into());
            ui.set_state_detail(detail.into());
            ui.set_running(running);
            ui.set_busy(busy);
            ui.set_restart_available(restart_available);
            ui.set_error_text(error.as_str().into());
            {
                let mut groups = group_state.lock().expect("group drafts poisoned");
                for group in groups.iter_mut() {
                    if !running && !busy {
                        group.reset_telemetry();
                    }
                    group.telemetry.runtime_error = !error.is_empty();
                }
            }
            if !error.is_empty() {
                ui.set_diagnostic_summary(error.as_str().into());
                let ui = ui.as_weak();
                let error_revision = error_revision.clone();
                let group_state = group_state.clone();
                let active_group = active_group.clone();
                let tray = tray.clone();
                slint::Timer::single_shot(Duration::from_secs(5), move || {
                    if error_revision.load(Ordering::Relaxed) != revision {
                        return;
                    }
                    if let Some(ui) = ui.upgrade() {
                        ui.set_error_text("".into());
                        if !ui.get_running() && !ui.get_busy() && !ui.get_restart_available() {
                            let mut groups = group_state.lock().expect("group drafts poisoned");
                            for group in groups.iter_mut() {
                                group.telemetry.runtime_error = false;
                            }
                            let active = *active_group.lock().expect("active group poisoned");
                            project_group_telemetry(&ui, &tray, &groups, active);
                            if ui.get_selected_display() >= 0 {
                                ui.set_state("Stopped".into());
                                ui.set_state_detail("Choose a display to start".into());
                            } else {
                                ui.set_state("No displays".into());
                                ui.set_state_detail("Connect or enable a physical display".into());
                            }
                        }
                    }
                });
            }
            let groups = group_state.lock().expect("group drafts poisoned");
            let active = *active_group.lock().expect("active group poisoned");
            project_group_telemetry(ui, &tray, &groups, active);
            drop(groups);
            tray.set_status(state);
            if !running && !busy && pending_config_reload.swap(false, Ordering::AcqRel) {
                let restart = pending_profile_restart.swap(false, Ordering::AcqRel);
                reload_display_overrides(ui, display_metadata, display_overrides);
                let reloaded = apply_config_reload(
                    ui,
                    &tray,
                    display_metadata,
                    group_state,
                    active_group,
                    profile_revision,
                    error_revision,
                );
                if reloaded && restart {
                    ui.invoke_start();
                }
            }
        }
    }
}

fn sunshine_web_url(base_port: u16) -> Result<String, String> {
    let web_port = base_port
        .checked_add(1)
        .ok_or_else(|| "The Sunshine Web port is outside the valid range".to_string())?;
    Ok(format!("https://localhost:{web_port}/"))
}

fn open_sunshine_panel(base_port: u16) -> Result<(), String> {
    let url = sunshine_web_url(base_port)?;
    Command::new("explorer.exe")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Couldn’t open the Sunshine Web panel: {error}"))
}

fn open_display_settings() -> Result<(), String> {
    Command::new("explorer.exe")
        .arg(DISPLAY_SETTINGS_URI)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Couldn’t open Windows display settings: {error}"))
}

fn open_project_home() -> Result<(), String> {
    Command::new("explorer.exe")
        .arg(PROJECT_HOME_URL)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Couldn’t open the SBMS repository: {error}"))
}

fn open_profile_directory() -> Result<(), String> {
    let profile_path = ConfigProfileStore::default_path()
        .map_err(|error| format!("Couldn’t locate the profile folder: {error}"))?;
    let directory = profile_path
        .parent()
        .ok_or_else(|| "Couldn’t locate the profile folder".to_string())?;

    let mut explorer = Command::new("explorer.exe");
    if profile_path.is_file() {
        explorer.arg(format!("/select,{}", profile_path.display()));
    } else {
        explorer.arg(directory);
    }

    explorer
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Couldn’t open the profile folder: {error}"))
}

fn refresh_lan_ip(ui: &QuickAccess) {
    match preferred_lan_ipv4() {
        Ok(Some(address)) => ui.set_sunshine_lan_ip(address.to_string().into()),
        Ok(None) => ui.set_sunshine_lan_ip("--".into()),
        Err(error) => {
            diagnostics::log(Level::Warn, "ui", "lan-ip", None, error);
            ui.set_sunshine_lan_ip("--".into());
        }
    }
}

fn surface_transient_error(ui: &QuickAccess, error_revision: &Arc<AtomicU64>, message: &str) {
    let revision = error_revision.fetch_add(1, Ordering::Relaxed) + 1;
    ui.set_error_text(message.into());
    let ui = ui.as_weak();
    let error_revision = error_revision.clone();
    slint::Timer::single_shot(Duration::from_secs(5), move || {
        if error_revision.load(Ordering::Relaxed) != revision {
            return;
        }
        if let Some(ui) = ui.upgrade() {
            ui.set_error_text("".into());
        }
    });
}

fn cancel_start_refresh(ui: &QuickAccess) {
    if ui.get_start_refresh_pending() {
        ui.set_start_refresh_pending(false);
        ui.set_busy(false);
        ui.set_state("Stopped".into());
        ui.set_state_detail("Choose a display to start".into());
    }
}

fn is_guid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 38
        && bytes[0] == b'{'
        && bytes[37] == b'}'
        && [9, 14, 19, 24].iter().all(|index| bytes[*index] == b'-')
        && bytes[1..37]
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

fn apply_display_overrides(displays: &mut [DisplayOption], overrides: &DisplayOverrides) {
    for display in displays {
        display.refresh_override_millihz = overrides.refresh_for(&display.id);
        display.physical_width_mm = display.detected_physical_width_mm;
        display.physical_height_mm = display.detected_physical_height_mm;
        let display_override = overrides.override_for(&display.id);
        display.physical_override_inches = display_override.map(|entry| entry.diagonal_inches);
        display.physical_override_aspect_ratio =
            display_override.and_then(|entry| entry.aspect_ratio);
        if let Some(diagonal_inches) = display.physical_override_inches
            && let Some((width_mm, height_mm)) = dimensions_from_diagonal(
                display,
                diagonal_inches,
                display.physical_override_aspect_ratio,
            )
        {
            display.physical_width_mm = Some(width_mm);
            display.physical_height_mm = Some(height_mm);
        }
    }
}

fn refresh_group_tab_details(groups: &mut [GroupDraft], displays: &[DisplayOption]) {
    for group in groups {
        group.tab_detail = group_tab_detail(group, displays);
    }
}

fn group_tab_detail(group: &GroupDraft, displays: &[DisplayOption]) -> String {
    if group.stream_only {
        return parse_screen_diagonal(&group.stream_diagonal)
            .map(|diagonal| format!("{diagonal:.0}″"))
            .unwrap_or_else(|_| "--".into());
    }
    group
        .target_id
        .as_deref()
        .and_then(|id| displays.iter().find(|display| display.id == id))
        .and_then(display_diagonal_inches)
        .map(|diagonal| format!("{diagonal:.0}″"))
        .unwrap_or_else(|| "—".into())
}

fn display_diagonal_inches(display: &DisplayOption) -> Option<f64> {
    Some(
        display
            .physical_width_mm?
            .hypot(display.physical_height_mm?)
            / MILLIMETERS_PER_INCH,
    )
}

fn dimensions_from_diagonal(
    display: &DisplayOption,
    diagonal_inches: f64,
    aspect_ratio: Option<AspectRatio>,
) -> Option<(f64, f64)> {
    let (width, height) = aspect_ratio
        .map(|ratio| (f64::from(ratio.width), f64::from(ratio.height)))
        .unwrap_or((
            f64::from(display.native_width),
            f64::from(display.native_height),
        ));
    let ratio_diagonal = width.hypot(height);
    (ratio_diagonal > 0.0).then(|| {
        let diagonal_mm = diagonal_inches * MILLIMETERS_PER_INCH;
        (
            diagonal_mm * width / ratio_diagonal,
            diagonal_mm * height / ratio_diagonal,
        )
    })
}

fn group_sizing_request(
    group: &GroupDraft,
    displays: &[DisplayOption],
) -> Result<SizingRequest, String> {
    let target = if group.stream_only {
        stream_target_geometry(
            &group.stream_width,
            &group.stream_height,
            &group.stream_diagonal,
            aspect_ratio_from_index(group.stream_aspect_ratio_index)?,
            rotation_from_index(group.stream_rotation_index)?,
        )?
    } else {
        let target = displays
            .iter()
            .find(|display| Some(&display.id) == group.target_id.as_ref())
            .ok_or_else(|| "Target screen is unavailable".to_string())?;
        display_geometry(target, "Target")?
    };
    let reference = match &group.reference_source {
        Some(ReferenceSource::Display(id)) => {
            if !group.stream_only && group.target_id.as_ref() == Some(id) {
                return Err("The reference screen is also selected as an output target".into());
            }
            let display = displays
                .iter()
                .find(|display| &display.id == id)
                .ok_or_else(|| "Reference screen is unavailable".to_string())?;
            display_geometry(display, "Reference")?
        }
        Some(ReferenceSource::Manual) => group
            .reference_geometry
            .or(group.sizing.map(|request| request.reference))
            .ok_or_else(|| "Configure the manual reference geometry".to_string())?,
        None => return Err("Choose a reference screen".into()),
    };
    Ok(SizingRequest {
        reference,
        target,
        strategy: group
            .sizing
            .map(|request| request.strategy)
            .unwrap_or(group.sizing_strategy),
        alignment: group.sizing.map(|request| request.alignment).unwrap_or(2),
        preferred_refresh_millihz: if group.stream_only {
            Some(parse_stream_refresh_millihz(&group.stream_refresh)?)
        } else {
            displays
                .iter()
                .find(|display| Some(&display.id) == group.target_id.as_ref())
                .map(|display| {
                    display
                        .refresh_override_millihz
                        .or(display.maximum_refresh_millihz)
                        .unwrap_or(display.current_refresh_millihz)
                })
        },
    })
}

fn refresh_group_sizing(groups: &mut [GroupDraft], displays: &[DisplayOption]) {
    let source = groups
        .first()
        .and_then(|group| group.reference_source.clone());
    if let Some(ReferenceSource::Display(id)) = &source
        && let Some(reference) = displays.iter().find(|display| &display.id == id)
        && let Ok(geometry) = display_geometry(reference, "Reference")
    {
        set_shared_reference(groups, source, Some(geometry));
    }
    for group in groups {
        // Keep the last complete request for lossless old-format persistence while
        // a screen is disconnected. Starting always validates current displays.
        if let Ok(request) = group_sizing_request(group, displays) {
            group.sizing = Some(request);
        }
    }
}

fn validate_live_group_sizing(
    groups: &[GroupDraft],
    displays: &[DisplayOption],
) -> Result<(), String> {
    validate_login_displays(groups, displays)?;
    for (index, group) in groups.iter().enumerate() {
        group_sizing_request(group, displays)
            .and_then(|request| request.calculate().map_err(|error| error.to_string()))
            .map_err(|error| format!("Group {}: {error}", index + 1))?;
    }
    Ok(())
}

fn screen_size_rows(displays: &[DisplayOption], drafts: &[ScreenSizeRow]) -> Vec<ScreenSizeRow> {
    displays
        .iter()
        .map(|display| {
            let draft = drafts
                .iter()
                .find(|row| row.display_id.eq_ignore_ascii_case(&display.id));
            let detected_size = match (
                display.detected_physical_width_mm,
                display.detected_physical_height_mm,
            ) {
                (Some(width), Some(height)) => {
                    format!("{:.1}", width.hypot(height) / MILLIMETERS_PER_INCH)
                }
                _ => String::new(),
            };
            let mut row = ScreenSizeRow {
                display_id: display.id.as_str().into(),
                name: display.name.as_str().into(),
                native_mode: format!("{} × {}", display.native_width, display.native_height).into(),
                detected_size: detected_size.into(),
                detected_refresh: format!(
                    "{} · {}",
                    if display.maximum_refresh_millihz.is_some() {
                        "Maximum"
                    } else {
                        "Current"
                    },
                    format_refresh(
                        display
                            .maximum_refresh_millihz
                            .unwrap_or(display.current_refresh_millihz)
                    )
                )
                .into(),
                manual_refresh: draft
                    .map(|row| row.manual_refresh.clone())
                    .unwrap_or_else(|| {
                        display
                            .refresh_override_millihz
                            .map(format_refresh)
                            .unwrap_or_default()
                            .into()
                    }),
                manual_inches: draft
                    .map(|row| row.manual_inches.clone())
                    .unwrap_or_else(|| {
                        display
                            .physical_override_inches
                            .map(|value| value.to_string())
                            .unwrap_or_default()
                            .into()
                    }),
                aspect_ratio: draft.map(|row| row.aspect_ratio).unwrap_or_else(|| {
                    display
                        .physical_override_aspect_ratio
                        .map(|ratio| aspect_ratio_option_index(ratio) + 1)
                        .unwrap_or(0)
                }),
                ..Default::default()
            };
            update_screen_size_row_preview(display, &mut row);
            row
        })
        .collect()
}

fn screen_size_row_override(
    display: &DisplayOption,
    row: &ScreenSizeRow,
) -> Result<Option<(f64, Option<AspectRatio>)>, String> {
    if row.manual_inches.trim().is_empty() {
        return Ok(None);
    }
    let diagonal = parse_screen_diagonal(row.manual_inches.as_str())?;
    let ratio = screen_override_aspect_ratio(row.aspect_ratio)?;
    dimensions_from_diagonal(display, diagonal, ratio)
        .ok_or_else(|| "Native aspect ratio unavailable".to_string())?;
    Ok(Some((diagonal, ratio)))
}

fn format_refresh(millihz: u32) -> String {
    format!("{:.3}", f64::from(millihz) / 1000.0)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

fn screen_refresh_override(row: &ScreenSizeRow) -> Result<Option<u32>, String> {
    if row.manual_refresh.trim().is_empty() {
        Ok(None)
    } else {
        parse_stream_refresh_millihz(row.manual_refresh.as_str()).map(Some)
    }
}

fn update_screen_size_row_preview(display: &DisplayOption, row: &mut ScreenSizeRow) {
    row.error = "".into();
    if let Err(error) = screen_refresh_override(row) {
        row.error = error.into();
    }
    let effective = match screen_size_row_override(display, row) {
        Ok(Some((diagonal, ratio))) => dimensions_from_diagonal(display, diagonal, ratio),
        Ok(None) => display
            .detected_physical_width_mm
            .zip(display.detected_physical_height_mm),
        Err(error) => {
            row.error = error.into();
            row.effective_size = "".into();
            return;
        }
    };
    row.effective_size = effective
        .map(|(width, height)| format!("{width:.0} × {height:.0} mm"))
        .unwrap_or_else(|| "Size unavailable".into())
        .into();
}

fn populate_screen_size_page(ui: &QuickAccess, displays: &[DisplayOption], preserve_drafts: bool) {
    let drafts = if preserve_drafts {
        ui.get_screen_size_rows().iter().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    ui.set_screen_size_rows(ModelRc::new(VecModel::from(screen_size_rows(
        displays, &drafts,
    ))));
    update_screen_size_validity(ui);
}

fn update_screen_size_validity(ui: &QuickAccess) {
    let rows = ui.get_screen_size_rows();
    ui.set_screen_size_valid(
        !ui.get_screen_size_save_blocked()
            && rows.row_count() > 0
            && rows.iter().all(|row| row.error.is_empty()),
    );
    // A corrupt override file must remain visible even while previewing edits.
    if !ui.get_screen_size_save_blocked() {
        ui.set_screen_size_error("".into());
    }
}

fn edit_screen_size_row(
    ui: &QuickAccess,
    displays: &[DisplayOption],
    index: i32,
    manual_inches: SharedString,
    aspect_ratio: i32,
) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    let rows = ui.get_screen_size_rows();
    let Some(mut row) = rows.row_data(index) else {
        return;
    };
    let Some(display) = displays
        .iter()
        .find(|display| row.display_id.eq_ignore_ascii_case(&display.id))
    else {
        return;
    };
    row.manual_inches = manual_inches;
    row.aspect_ratio = aspect_ratio;
    update_screen_size_row_preview(display, &mut row);
    // Keep the model and its other rows stable while the user types.
    rows.set_row_data(index, row);
    update_screen_size_validity(ui);
}

fn screen_size_override_candidate(
    current: &DisplayOverrides,
    displays: &[DisplayOption],
    rows: &[ScreenSizeRow],
) -> Result<DisplayOverrides, String> {
    if displays.is_empty() {
        return Err("No connected screens".into());
    }
    let mut candidate = current.clone();
    for display in displays {
        let row = rows
            .iter()
            .find(|row| row.display_id.eq_ignore_ascii_case(&display.id))
            .ok_or_else(|| format!("{}: screen is no longer available", display.name))?;
        candidate
            .set_refresh(display.id.clone(), screen_refresh_override(row)?)
            .map_err(|error| error.to_string())?;
        match screen_size_row_override(display, row)
            .map_err(|error| format!("{}: {error}", display.name))?
        {
            Some((diagonal, ratio)) => candidate
                .upsert(display.id.clone(), diagonal, ratio)
                .map_err(|error| error.to_string())?,
            None => {
                candidate.remove(&display.id);
            }
        }
    }
    Ok(candidate)
}

fn switch_group(
    ui: &QuickAccess,
    tray: &TrayHandle,
    next: i32,
    groups: &Arc<Mutex<Vec<GroupDraft>>>,
    active_group: &Arc<Mutex<usize>>,
    displays: &Arc<Mutex<Vec<DisplayOption>>>,
    profile_revision: &Arc<Mutex<ProfileRevision>>,
) {
    if next < 0 {
        return;
    }
    let displays = displays.lock().expect("display metadata poisoned");
    let mut groups = groups.lock().expect("group drafts poisoned");
    if next as usize >= groups.len() {
        return;
    }
    let current = *active_group.lock().expect("active group poisoned");
    snapshot_group(ui, &displays, &mut groups, current);
    let next = next as usize;
    *active_group.lock().expect("active group poisoned") = next;
    hydrate_group(ui, tray, &displays, &groups, next);
    persist_groups(ui, &groups, next, profile_revision);
}

fn stream_mode(ui: &QuickAccess, displays: &[DisplayOption]) -> Result<VirtualMode, String> {
    let request = geometry_request(ui, displays)?
        .ok_or_else(|| "Enter the reference display measurements".to_string())?;
    let result = request.calculate().map_err(|error| error.to_string())?;
    let refresh_millihz = parse_stream_refresh_millihz(ui.get_stream_refresh().as_str())?;
    VirtualMode::from_millihz(
        result.virtual_mode.width,
        result.virtual_mode.height,
        refresh_millihz,
    )
    .map_err(|error| error.to_string())
}

fn validate_stream_fields(ui: &QuickAccess, displays: &[DisplayOption]) -> Option<VirtualMode> {
    match stream_mode(ui, displays) {
        Ok(mode) => {
            ui.set_stream_error("".into());
            let mode_text = format!("{} × {}", mode.width, mode.height);
            let mode_ratio = stream_aspect_ratio(&mode.width.to_string(), &mode.height.to_string())
                .unwrap_or_default();
            let direction = rotation_label(ui.get_stream_rotation()).unwrap_or("Unknown direction");
            let detail = format!(
                "{} Hz · {} · {}",
                ui.get_stream_refresh(),
                mode_ratio,
                direction
            );
            ui.set_stream_result(mode_text.as_str().into());
            ui.set_stream_result_detail(detail.into());
            ui.set_geometry_configured(true);
            ui.set_geometry_summary(mode_text.into());
            ui.set_geometry_summary_detail(
                format!(
                    "Stream only · {} · {} Hz",
                    direction,
                    ui.get_stream_refresh()
                )
                .into(),
            );
            Some(mode)
        }
        Err(error) => {
            ui.set_stream_error(error.into());
            None
        }
    }
}

fn update_stream_suggestions(ui: &QuickAccess) {
    let width = ui.get_stream_width().to_string();
    let height = ui.get_stream_height().to_string();
    let aspect_ratio =
        aspect_ratio_from_index(ui.get_stream_aspect_ratio_index()).unwrap_or(AspectRatio {
            width: DEFAULT_STREAM_ASPECT_WIDTH as u32,
            height: DEFAULT_STREAM_ASPECT_HEIGHT as u32,
        });

    set_stream_dimension_suggestion(
        &width,
        &height,
        COMMON_WIDTHS,
        u64::from(aspect_ratio.width),
        u64::from(aspect_ratio.height),
        |value| ui.set_stream_width_suggestion(value),
        |value| ui.set_stream_width_suffix(value),
    );
    set_stream_dimension_suggestion(
        &height,
        &width,
        COMMON_HEIGHTS,
        u64::from(aspect_ratio.height),
        u64::from(aspect_ratio.width),
        |value| ui.set_stream_height_suggestion(value),
        |value| ui.set_stream_height_suffix(value),
    );
    ui.set_stream_aspect_ratio(
        stream_aspect_ratio(&width, &height)
            .unwrap_or_default()
            .into(),
    );
}

fn validate_group_drafts(groups: &[GroupDraft]) -> Result<Vec<ValidatedGroupDraft>, String> {
    groups
        .iter()
        .enumerate()
        .map(|(index, group)| group.validate(index + 1))
        .collect()
}

fn build_mapping_plan(groups: &[ValidatedGroupDraft]) -> Result<MappingPlan, String> {
    let requests = groups
        .iter()
        .enumerate()
        .map(|(index, group)| group.to_mapping_request(index + 1))
        .collect::<Result<Vec<_>, String>>()?;
    MappingPlan::new(requests).map_err(|error| error.to_string())
}

fn selected_display_id(ui: &QuickAccess, index: i32) -> Option<String> {
    (index >= 0)
        .then(|| ui.get_display_ids().row_data(index as usize))
        .flatten()
        .map(|id| id.to_string())
}

fn selected_reference_source(ui: &QuickAccess) -> Option<ReferenceSource> {
    let index = ui.get_selected_reference();
    let display_count = ui.get_reference_ids().row_count() as i32;
    if index == display_count && ui.get_reference_labels().row_count() == display_count as usize + 1
    {
        return Some(ReferenceSource::Manual);
    }
    (index >= 0)
        .then(|| ui.get_reference_ids().row_data(index as usize))
        .flatten()
        .map(|id| ReferenceSource::Display(id.to_string()))
}

fn rebuild_reference_options(
    ui: &QuickAccess,
    displays: &[DisplayOption],
    groups: &[GroupDraft],
    desired_source: Option<ReferenceSource>,
) {
    let target_id = selected_display_id(ui, ui.get_selected_display());
    let candidate_indices: Vec<_> = reference_candidate_indices(displays, target_id.as_deref())
        .into_iter()
        .filter(|index| {
            !groups.iter().any(|group| {
                !group.stream_only
                    && group.target_id.as_deref() == Some(displays[*index].id.as_str())
            })
        })
        .collect();
    let candidates: Vec<_> = candidate_indices
        .iter()
        .map(|index| &displays[*index])
        .collect();
    let mut names: Vec<_> = candidates
        .iter()
        .map(|display| SharedString::from(display.name.as_str()))
        .collect();
    let mut labels: Vec<_> = candidates
        .iter()
        .map(|display| {
            SharedString::from(
                if display.physical_width_mm.is_some() && display.physical_height_mm.is_some() {
                    display.label.clone()
                } else {
                    format!("{} · Size unavailable", display.label)
                },
            )
        })
        .collect();
    let mut ids: Vec<_> = candidates
        .iter()
        .map(|display| SharedString::from(display.id.as_str()))
        .collect();
    let selected_index = if let Some(ReferenceSource::Display(id)) = &desired_source
        && !candidates.iter().any(|display| &display.id == id)
    {
        let index = ids.len() as i32;
        names.push("Unavailable".into());
        labels.push("Unavailable · Saved reference screen".into());
        ids.push(id.as_str().into());
        index
    } else {
        reference_selection_index(displays, &candidate_indices, desired_source.as_ref())
    };
    names.push("Manual".into());
    labels.push("Manual · Enter display geometry".into());
    ui.set_reference_names(ModelRc::new(Rc::new(VecModel::from(names))));
    ui.set_reference_labels(ModelRc::new(Rc::new(VecModel::from(labels))));
    ui.set_reference_ids(ModelRc::new(Rc::new(VecModel::from(ids))));
    ui.set_selected_reference(selected_index);
}

fn reference_candidate_indices(displays: &[DisplayOption], target_id: Option<&str>) -> Vec<usize> {
    displays
        .iter()
        .enumerate()
        .filter_map(|(index, display)| (target_id != Some(display.id.as_str())).then_some(index))
        .collect()
}

fn reference_selection_index(
    displays: &[DisplayOption],
    candidates: &[usize],
    desired_source: Option<&ReferenceSource>,
) -> i32 {
    let manual_index = candidates.len() as i32;
    match desired_source {
        Some(ReferenceSource::Manual) => manual_index,
        Some(ReferenceSource::Display(id)) => candidates
            .iter()
            .position(|index| displays[*index].id == *id)
            .map(|index| index as i32)
            .unwrap_or(if candidates.is_empty() {
                manual_index
            } else {
                0
            }),
        None => {
            if candidates.is_empty() {
                manual_index
            } else {
                0
            }
        }
    }
}

fn load_group_config(ui: &QuickAccess) -> LoadedGroups {
    let snapshot = match ConfigProfileStore::default_store().and_then(|store| store.load_active()) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            diagnostics::log(Level::Error, "config", "load", None, error.to_string());
            set_geometry_unconfigured(ui);
            ui.set_geometry_save_blocked(true);
            ui.set_geometry_error(error.to_string().into());
            return default_loaded_groups();
        }
    };
    ui.set_geometry_save_blocked(false);
    ui.set_preferred_gpu(
        snapshot
            .config
            .preferred_gpu
            .as_deref()
            .unwrap_or("")
            .into(),
    );
    gpu::refresh_options(ui);
    loaded_groups(snapshot)
}

fn loaded_groups(snapshot: crate::config::ProfileSnapshot) -> LoadedGroups {
    let mut groups = snapshot
        .config
        .groups
        .iter()
        .map(GroupDraft::from_config)
        .collect::<Vec<_>>();
    let active = snapshot
        .config
        .selected_group_id
        .and_then(|id| groups.iter().position(|group| group.id == id))
        .unwrap_or(0);
    normalize_shared_reference(&mut groups, active);
    LoadedGroups {
        groups,
        active,
        profile: snapshot.profile,
    }
}

fn default_loaded_groups() -> LoadedGroups {
    LoadedGroups {
        groups: vec![GroupDraft::new(0)],
        active: 0,
        profile: ProfileRevision {
            id: "default".into(),
            revision: 0,
        },
    }
}

fn apply_config_reload(
    ui: &QuickAccess,
    tray: &TrayHandle,
    displays: &Arc<Mutex<Vec<DisplayOption>>>,
    groups: &Arc<Mutex<Vec<GroupDraft>>>,
    active_group: &Arc<Mutex<usize>>,
    profile_revision: &Arc<Mutex<ProfileRevision>>,
    error_revision: &Arc<AtomicU64>,
) -> bool {
    let snapshot = match ConfigProfileStore::default_store().and_then(|store| store.load_active()) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            diagnostics::log(Level::Error, "config", "reload", None, error.to_string());
            ui.set_geometry_save_blocked(true);
            ui.set_geometry_valid(false);
            ui.set_geometry_error(error.to_string().into());
            return false;
        }
    };
    ui.set_preferred_gpu(
        snapshot
            .config
            .preferred_gpu
            .as_deref()
            .unwrap_or("")
            .into(),
    );
    gpu::refresh_options(ui);
    let mut loaded = loaded_groups(snapshot);
    let displays = displays.lock().expect("display metadata poisoned");
    let mut groups = groups.lock().expect("group drafts poisoned");
    for group in &mut loaded.groups {
        if let Some(previous) = groups.iter().find(|previous| previous.id == group.id) {
            group.telemetry = previous.telemetry.clone();
        }
    }
    refresh_group_sizing(&mut loaded.groups, &displays);
    refresh_group_tab_details(&mut loaded.groups, &displays);
    *groups = loaded.groups;
    let mut active = active_group.lock().expect("active group poisoned");
    *active = loaded.active;
    *profile_revision
        .lock()
        .expect("config profile revision poisoned") = loaded.profile.clone();
    ui.set_geometry_save_blocked(false);
    ui.set_geometry_error("".into());
    hydrate_group(ui, tray, &displays, &groups, *active);
    if let Err(error) = refresh_profile_projection(ui) {
        diagnostics::log(Level::Warn, "config", "profile-list", None, &error);
        surface_transient_error(ui, error_revision, &error);
    }
    diagnostics::log(
        Level::Info,
        "config",
        "reload",
        None,
        format!(
            "loaded profile={} revision={}",
            loaded.profile.id, loaded.profile.revision
        ),
    );
    true
}

fn refresh_profile_projection(ui: &QuickAccess) -> Result<(), String> {
    let profiles = ConfigProfileStore::default_store()
        .and_then(|store| store.list())
        .map_err(|error| format!("Couldn’t load configuration profiles: {error}"))?;
    project_profiles(ui, &profiles);
    Ok(())
}

fn current_ui_error(ui: &QuickAccess, fallback: &str) -> String {
    let error_text = ui.get_error_text();
    if !error_text.trim().is_empty() {
        return error_text.to_string();
    }
    let geometry_error = ui.get_geometry_error();
    if !geometry_error.trim().is_empty() {
        return geometry_error.to_string();
    }
    let screen_size_error = ui.get_screen_size_error();
    if !screen_size_error.trim().is_empty() {
        return screen_size_error.to_string();
    }
    fallback.to_string()
}

fn reload_display_overrides(
    ui: &QuickAccess,
    displays: &Arc<Mutex<Vec<DisplayOption>>>,
    display_overrides: &Arc<Mutex<DisplayOverrides>>,
) {
    match DisplayOverrideStore::default_store().and_then(|store| store.load()) {
        Ok(outcome) => {
            ui.set_screen_size_save_blocked(outcome.warning.is_some());
            ui.set_screen_size_error(outcome.warning.as_deref().unwrap_or("").into());
            *display_overrides
                .lock()
                .expect("display overrides poisoned") = outcome.overrides.clone();
            let mut displays = displays.lock().expect("display metadata poisoned");
            apply_display_overrides(&mut displays, &outcome.overrides);
            if ui.get_page() == QuickAccessPage::ScreenSize {
                populate_screen_size_page(ui, &displays, false);
            }
        }
        Err(error) => {
            diagnostics::log(
                Level::Warn,
                "config",
                "override-reload",
                None,
                error.to_string(),
            );
            ui.set_screen_size_save_blocked(true);
            ui.set_screen_size_error(error.to_string().into());
        }
    }
}

fn project_profiles(ui: &QuickAccess, profiles: &ConfigProfiles) {
    let names = profiles
        .profiles
        .iter()
        .map(|profile| SharedString::from(profile.id.as_str()))
        .collect::<Vec<_>>();
    ui.set_profile_names(ModelRc::new(Rc::new(VecModel::from(names))));
    ui.set_active_profile_name(profiles.active_profile.as_str().into());
    ui.set_auto_map_on_login(profiles.auto_map_on_login);
    ui.set_max_profile_count(MAX_CONFIG_PROFILES as i32);
}

fn persist_groups(
    ui: &QuickAccess,
    groups: &[GroupDraft],
    active: usize,
    profile_revision: &Arc<Mutex<ProfileRevision>>,
) -> bool {
    if ui.get_geometry_save_blocked() {
        return false;
    }
    let validated = match validate_group_drafts(groups) {
        Ok(validated) => validated,
        Err(error) => {
            surface_persistence_error(ui, &error);
            return false;
        }
    };
    persist_validated_groups(ui, &validated, active, profile_revision)
}

fn persist_validated_groups(
    ui: &QuickAccess,
    groups: &[ValidatedGroupDraft],
    active: usize,
    profile_revision: &Arc<Mutex<ProfileRevision>>,
) -> bool {
    if ui.get_geometry_save_blocked() {
        return false;
    }
    let persisted = groups.iter().map(ValidatedGroupDraft::to_config).collect();
    let Some(selected_group_id) = groups.get(active).map(ValidatedGroupDraft::id) else {
        surface_persistence_error(ui, "The selected mapping group no longer exists");
        return false;
    };
    let config = AppConfig {
        groups: persisted,
        preferred_gpu: gpu::selection(ui),
        selected_group_id: Some(selected_group_id),
        ..AppConfig::default()
    };
    let expected = profile_revision
        .lock()
        .expect("config profile revision poisoned")
        .clone();
    let save_generation = begin_profile_save(ui);
    let result = ConfigProfileStore::default_store()
        .and_then(|store| store.save_active_if_revision(&expected, &config));
    match result {
        Ok(snapshot) => {
            *profile_revision
                .lock()
                .expect("config profile revision poisoned") = snapshot.profile;
            finish_profile_save(ui.as_weak(), save_generation, true);
            true
        }
        Err(error) => {
            finish_profile_save(ui.as_weak(), save_generation, false);
            surface_persistence_error(ui, &error.to_string());
            false
        }
    }
}

fn begin_profile_save(ui: &QuickAccess) -> u64 {
    let generation = PROFILE_SAVE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    ui.set_profile_saving(true);
    generation
}

fn finish_profile_save(ui: slint::Weak<QuickAccess>, generation: u64, succeeded: bool) {
    let finish = move || {
        if PROFILE_SAVE_GENERATION.load(Ordering::Acquire) != generation {
            return;
        }
        if let Some(ui) = ui.upgrade() {
            ui.set_profile_saving(false);
        }
    };
    if succeeded {
        // Keep the real write transition visible long enough to be perceived.
        // The timer only controls presentation; success still comes from the store.
        slint::Timer::single_shot(Duration::from_millis(800), finish);
    } else {
        finish();
    }
}

fn surface_persistence_error(ui: &QuickAccess, error: &str) {
    ui.set_error_text(format!("Couldn’t save mapping groups: {error}").into());
    ui.set_state_detail("Mapping group changes were not saved".into());
    ui.set_geometry_error(error.into());
}

fn reposition_after_layout(ui: slint::Weak<QuickAccess>) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = ui.upgrade() {
            win32_flyout::position(ui.window());
            ui.window().request_redraw();
        }
    });
}

fn show_flyout(ui: &QuickAccess, play_intro: bool) {
    if !ui.window().is_visible() {
        ui.set_update_visible(ui.get_update_ready());
    }
    let intro_generation = (play_intro && !ui.get_update_visible())
        .then(|| INTRO_GENERATION.fetch_add(1, Ordering::AcqRel) + 1);
    if ui.get_update_visible() {
        ui.set_intro_active(false);
    }
    if intro_generation.is_some() {
        ui.set_intro_stage(0);
        ui.set_intro_active(true);
    }
    refresh_lan_ip(ui);
    win32_flyout::position(ui.window());

    // Slint 1.17's winit software renderer can retain a reused-buffer cache
    // after Windows clears a hidden window during a display-topology change.
    // Taking a snapshot temporarily selects a new repaint buffer and clears
    // that cache, so the visible frame below is rendered in full.
    let _ = ui.window().take_snapshot();
    if let Err(error) = ui.show() {
        diagnostics::log(Level::Warn, "ui", "flyout-show", None, error.to_string());
        return;
    }
    let flyout = ui.as_weak();
    win32_flyout::observe_outside_clicks(move |point| {
        if let Some(flyout) = flyout.upgrade()
            && win32_flyout::should_dismiss_on_press(flyout.window(), point)
        {
            diagnostics::log(
                Level::Debug,
                "ui",
                "flyout-dismiss",
                None,
                "mouse pressed on desktop, taskbar, or fullscreen window",
            );
            flyout.invoke_dismiss();
        }
    });

    // A display-mode change can leave a hidden HWND with pending monitor state.
    // ShowWindow/winit applies that state while showing and may overwrite the
    // pre-show position, so correct it once the native window is visible.
    win32_flyout::position(ui.window());
    let activated = win32_flyout::activate(ui.window());
    diagnostics::log(
        Level::Debug,
        "ui",
        "flyout-activate",
        None,
        format!("attempt=immediate foreground={activated}"),
    );
    ui.window().request_redraw();

    // Explorer's tray rectangle and the monitor work area can settle one event
    // loop turn after a refresh-rate/topology change. Re-read both instead of
    // retaining coordinates from before the window became visible.
    let reposition_ui = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = reposition_ui.upgrade() {
            win32_flyout::position(ui.window());
            ui.window().request_redraw();
        }
    });

    if let Some(generation) = intro_generation {
        play_launch_intro(ui.as_weak(), generation);
    }
}

fn play_launch_intro(ui: slint::Weak<QuickAccess>, generation: u64) {
    // Solid tiles -> carve MS -> move the mark -> B/S enter and recoil immediately.
    for (delay_ms, stage) in [
        (420, 1),
        (543, 2),
        (665, 3),
        (788, 4),
        (910, 5),
        (1_033, 6),
        (1_155, 7),
        (1_278, 8),
        (1_400, 9),
        (1_523, 10),
        (1_645, 11),
        (1_768, 12),
        (1_890, 13),
        (2_013, 14),
        (2_135, 15),
        (2_258, 16),
        (2_380, 17),
    ] {
        let ui = ui.clone();
        slint::Timer::single_shot(Duration::from_millis(delay_ms), move || {
            if INTRO_GENERATION.load(Ordering::Acquire) == generation
                && let Some(ui) = ui.upgrade()
            {
                ui.set_intro_stage(stage);
            }
        });
    }

    slint::Timer::single_shot(Duration::from_millis(2_660), move || {
        if INTRO_GENERATION.load(Ordering::Acquire) == generation
            && let Some(ui) = ui.upgrade()
        {
            ui.set_intro_active(false);
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn login_mapping_never_substitutes_a_missing_saved_screen() {
        let displays = vec![display_option("other", "Other monitor")];
        let mut group = super::GroupDraft::new(0);
        group.target_id = Some("saved".into());
        assert!(super::validate_login_displays(&[group.clone()], &displays).is_err());
        group.target_id = Some("other".into());
        assert!(super::validate_login_displays(&[group.clone()], &displays).is_ok());
        group.reference_source = Some(crate::config::ReferenceSource::Display("missing".into()));
        assert!(super::validate_login_displays(&[group.clone()], &displays).is_err());
        group.stream_only = true;
        group.reference_source = None;
        assert!(super::validate_login_displays(&[group], &[]).is_ok());
    }

    #[test]
    fn login_mapping_starts_once_after_refresh_and_cancels_on_error() {
        use crate::controller::ControllerEvent;
        use std::sync::atomic::AtomicBool;
        let pending = AtomicBool::new(true);
        assert!(!super::take_login_start(
            &pending,
            &ControllerEvent::Fps {
                id: 0,
                fps: Some(60)
            }
        ));
        assert!(super::take_login_start(
            &pending,
            &ControllerEvent::Displays(vec![])
        ));
        assert!(!super::take_login_start(
            &pending,
            &ControllerEvent::Displays(vec![])
        ));
        let disabled = AtomicBool::new(false);
        assert!(!super::take_login_start(
            &disabled,
            &ControllerEvent::Displays(vec![])
        ));

        let pending = AtomicBool::new(true);
        let failure = ControllerEvent::State {
            state: "Error",
            detail: String::new(),
            running: false,
            busy: false,
            error: "Display enumeration failed".into(),
            restart_available: false,
        };
        assert!(!super::take_login_start(&pending, &failure));
        assert!(!super::take_login_start(
            &pending,
            &ControllerEvent::Displays(vec![])
        ));
    }

    use super::{GroupDraft, build_mapping_plan, validate_group_drafts};
    use crate::config::ReferenceSource;
    use crate::controller::DisplayOption;
    use crate::geometry::{
        AspectRatio, DisplayGeometry, PhysicalMeasurement, PixelSize, Rotation, SizingRequest,
        SizingStrategy,
    };
    use crate::limits::MILLIMETERS_PER_INCH;
    use crate::mapping::MappingRoute;

    fn display_option(id: &str, name: &str) -> DisplayOption {
        DisplayOption {
            id: id.into(),
            name: name.into(),
            label: format!("{name} · 2560×1440"),
            native_width: 2560,
            native_height: 1440,
            detected_physical_width_mm: Some(527.0),
            detected_physical_height_mm: Some(296.0),
            physical_width_mm: Some(527.0),
            physical_height_mm: Some(296.0),
            physical_override_inches: None,
            physical_override_aspect_ratio: None,
            maximum_refresh_millihz: Some(60_000),
            current_refresh_millihz: 60_000,
            refresh_override_millihz: None,
            rotation: Rotation::Deg0,
        }
    }

    #[test]
    fn refresh_notice_ignores_equivalent_nominal_rates() {
        assert!(!super::refresh_rates_differ(60_000, 59_940));
        assert!(!super::refresh_rates_differ(330_000, 330_001));
        assert!(super::refresh_rates_differ(330_000, 144_000));
        assert!(super::refresh_rates_differ(60_000, 144_000));
    }

    #[test]
    fn mirror_refresh_tracks_maximum_and_persisted_override_without_stale_values() {
        let mut display = display_option("panel", "Panel");
        display.maximum_refresh_millihz = Some(119_880);
        display.current_refresh_millihz = 60_000;
        let mut group = GroupDraft::new(0);
        group.target_id = Some(display.id.clone());
        group.reference_source = Some(ReferenceSource::Manual);
        group.reference_geometry = Some(test_geometry(3840, 2160));
        let mut old = super::group_sizing_request(&group, &[display.clone()]).unwrap();
        old.preferred_refresh_millihz = Some(240_000);
        group.sizing = Some(old);
        assert_eq!(
            super::group_sizing_request(&group, &[display.clone()])
                .unwrap()
                .preferred_refresh_millihz,
            Some(119_880)
        );
        display.refresh_override_millihz = Some(90_000);
        let mut groups = vec![group];
        super::refresh_group_sizing(&mut groups, &[display.clone()]);
        let validated = super::validate_group_drafts(&groups).unwrap();
        let plan = super::build_mapping_plan(&validated).unwrap();
        assert_eq!(plan.groups[0].mode.refresh_numerator, 90);
        display.refresh_override_millihz = None;
        display.maximum_refresh_millihz = None;
        assert_eq!(
            super::group_sizing_request(&groups[0], &[display])
                .unwrap()
                .preferred_refresh_millihz,
            Some(60_000)
        );

        let mut displays = vec![display_option("panel", "Panel")];
        let original: crate::config::DisplayOverrides =
            serde_json::from_str(r#"{"version":1,"displays":[]}"#).unwrap();
        let mut rows = super::screen_size_rows(&displays, &[]);
        rows[0].manual_refresh = "119.88".into();
        let candidate = super::screen_size_override_candidate(&original, &displays, &rows).unwrap();
        let encoded = serde_json::to_string(&candidate).unwrap();
        let restored = serde_json::from_str(&encoded).unwrap();
        super::apply_display_overrides(&mut displays, &restored);
        assert!(candidate.override_for("panel").is_none());
        assert_eq!(candidate.refresh_for("PANEL"), Some(119_880));
        assert_eq!(
            super::screen_size_rows(&displays, &[])[0].manual_refresh,
            "119.88"
        );
        rows[0].manual_refresh = "".into();
        assert_eq!(
            super::screen_size_override_candidate(&candidate, &displays, &rows)
                .unwrap()
                .refresh_for("panel"),
            None
        );
        rows[0].manual_refresh = "0".into();
        super::update_screen_size_row_preview(&displays[0], &mut rows[0]);
        assert!(!rows[0].error.is_empty());
        assert!(super::screen_size_override_candidate(&candidate, &displays, &rows).is_err());
    }

    #[test]
    fn screen_size_batch_commits_all_valid_rows_or_preserves_current_overrides() {
        let displays = vec![display_option("a", "Alpha"), display_option("b", "Beta")];
        let mut current = crate::config::DisplayOverrides::default();
        current.upsert("offline".into(), 32.0, None).unwrap();
        let original = current.clone();
        let mut rows = super::screen_size_rows(&displays, &[]);
        rows[0].manual_inches = "24.25".into();
        rows[1].manual_inches = "15.6".into();
        rows[1].aspect_ratio = 2;

        let candidate = super::screen_size_override_candidate(&current, &displays, &rows).unwrap();
        assert_eq!(current, original);
        assert_eq!(candidate.override_for("a").unwrap().diagonal_inches, 24.25);
        assert_eq!(candidate.override_for("a").unwrap().aspect_ratio, None);
        assert_eq!(candidate.override_for("b").unwrap().diagonal_inches, 15.6);
        assert_eq!(
            candidate.override_for("b").unwrap().aspect_ratio,
            Some(AspectRatio {
                width: 16,
                height: 10,
            })
        );
        assert_eq!(
            candidate.override_for("offline"),
            current.override_for("offline")
        );

        let mut applied = displays;
        super::apply_display_overrides(&mut applied, &candidate);
        let reopened = super::screen_size_rows(&applied, &[]);
        assert_eq!(reopened[0].manual_inches, "24.25");
        assert_eq!(reopened[1].manual_inches, "15.6");
        assert_eq!(reopened[1].aspect_ratio, 2);

        let displays = vec![display_option("a", "Alpha"), display_option("b", "Beta")];
        let mut current = crate::config::DisplayOverrides::default();
        current.upsert("a".into(), 24.0, None).unwrap();
        let original = current.clone();
        let mut rows = super::screen_size_rows(&displays, &[]);
        rows[0].manual_inches = "27".into();
        rows[1].manual_inches = "invalid".into();
        super::update_screen_size_row_preview(&displays[1], &mut rows[1]);
        assert!(!rows[1].error.is_empty());
        assert!(rows[1].effective_size.is_empty());

        assert!(
            super::screen_size_override_candidate(&current, &displays, &rows)
                .unwrap_err()
                .starts_with("Beta:")
        );
        assert_eq!(current, original);
    }

    #[test]
    fn screen_size_refresh_preserves_drafts_by_id_when_displays_reorder() {
        let displays = vec![display_option("a", "Alpha"), display_option("b", "Beta")];
        let mut rows = super::screen_size_rows(&displays, &[]);
        rows[0].manual_inches = "27.".into();
        rows[0].aspect_ratio = 2;
        rows[1].manual_inches = "invalid".into();
        let mut changed = display_option("A", "Alpha updated");
        changed.native_width = 3840;
        changed.native_height = 2160;
        let refreshed = super::screen_size_rows(
            &[displays[1].clone(), changed, display_option("c", "Gamma")],
            &rows,
        );
        assert_eq!(refreshed[0].display_id, "b");
        assert_eq!(refreshed[0].manual_inches, "invalid");
        assert!(!refreshed[0].error.is_empty());
        assert_eq!(refreshed[1].manual_inches, "27.");
        assert_eq!(refreshed[1].aspect_ratio, 2);
        assert_eq!(refreshed[1].name, "Alpha updated");
        assert_eq!(refreshed[1].native_mode, "3840 × 2160");
        assert!(refreshed[2].manual_inches.is_empty());
        assert_eq!(refreshed[2].aspect_ratio, 0);
    }

    fn test_geometry(width: u32, height: u32) -> DisplayGeometry {
        DisplayGeometry {
            native_pixels: PixelSize { width, height },
            physical: PhysicalMeasurement::DimensionsMm {
                width: f64::from(width),
                height: f64::from(height),
            },
            aspect_ratio: None,
            rotation: Rotation::Deg0,
        }
    }

    #[test]
    fn mapping_plans_preserve_stream_density_and_mirror_rotation() {
        let mut mirror = GroupDraft::new(0);
        mirror.target_id = Some("physical-a".into());
        let mut stream = GroupDraft::new(3);
        stream.stream_only = true;
        stream.stream_width = "5120".into();
        stream.stream_height = "2880".into();
        stream.stream_diagonal = "48.8".into();
        stream.stream_refresh = "60".into();
        stream.sizing = Some(SizingRequest {
            reference: test_geometry(2560, 1440),
            target: test_geometry(5120, 2880),
            strategy: SizingStrategy::MatchPhysicalSize,
            alignment: 2,
            preferred_refresh_millihz: Some(60_000),
        });

        let validated = validate_group_drafts(&[mirror, stream]).unwrap();
        let plan = build_mapping_plan(&validated).expect("mixed plan should be valid");
        assert_eq!(plan.groups[0].id, 0);
        assert_eq!(
            plan.groups[0].route,
            MappingRoute::Mirror {
                target: "physical-a".into()
            }
        );
        assert_eq!(plan.groups[1].id, 3);
        assert_eq!(plan.groups[1].route, MappingRoute::StreamOnly);
        assert_eq!(plan.groups[1].mode.width, 5120);
        assert_eq!(plan.groups[1].mode.height, 2880);
        assert_eq!(plan.groups[1].mode.refresh_numerator, 60);
        assert_eq!(plan.groups[1].mode.refresh_denominator, 1);

        let mut stream = GroupDraft::new(0);
        stream.stream_only = true;
        stream.stream_width = "2560".into();
        stream.stream_height = "1600".into();
        stream.stream_diagonal = "24".into();
        stream.stream_refresh = "60".into();
        stream.sizing = Some(SizingRequest {
            reference: DisplayGeometry {
                native_pixels: PixelSize {
                    width: 1920,
                    height: 1200,
                },
                physical: PhysicalMeasurement::DimensionsMm {
                    width: 960.0,
                    height: 600.0,
                },
                aspect_ratio: None,
                rotation: Rotation::Deg0,
            },
            target: test_geometry(2560, 1600),
            strategy: SizingStrategy::MatchPhysicalSize,
            alignment: 2,
            preferred_refresh_millihz: Some(60_000),
        });

        let validated = validate_group_drafts(&[stream]).unwrap();
        let plan = build_mapping_plan(&validated).unwrap();
        assert_eq!(plan.groups[0].mode.width, 5120);
        assert_eq!(plan.groups[0].mode.height, 3200);
        assert_eq!(plan.groups[0].route, MappingRoute::StreamOnly);

        let mut mirror = GroupDraft::new(0);
        mirror.target_id = Some("physical-a".into());
        mirror.sizing = Some(SizingRequest {
            reference: test_geometry(3840, 2160),
            target: DisplayGeometry {
                rotation: Rotation::Deg90,
                ..test_geometry(2560, 1440)
            },
            strategy: SizingStrategy::MatchPhysicalSize,
            alignment: 2,
            preferred_refresh_millihz: Some(240_000),
        });

        let validated = validate_group_drafts(&[mirror]).unwrap();
        let plan = build_mapping_plan(&validated).unwrap();
        assert_eq!(plan.groups[0].rotation, Rotation::Deg90);
    }

    #[test]
    fn persisted_stream_group_round_trips_every_user_setting() {
        let mut original = GroupDraft::new(5);
        original.stream_only = true;
        original.reference_source = Some(ReferenceSource::Manual);
        original.stream_width = "4640".into();
        original.stream_height = "2610".into();
        original.stream_diagonal = "31.5".into();
        original.stream_refresh = "119.88".into();
        original.stream_aspect_ratio_index = 4;
        original.stream_rotation_index = 2;
        original.sizing = Some(SizingRequest {
            reference: test_geometry(3840, 2160),
            target: DisplayGeometry {
                native_pixels: PixelSize {
                    width: 4640,
                    height: 2610,
                },
                physical: PhysicalMeasurement::DiagonalMm(31.5 * MILLIMETERS_PER_INCH),
                aspect_ratio: Some(AspectRatio {
                    width: 21,
                    height: 9,
                }),
                rotation: Rotation::Deg90,
            },
            strategy: SizingStrategy::RoundedScale,
            alignment: 2,
            preferred_refresh_millihz: Some(119_880),
        });

        let config = original.validate(1).unwrap().to_config();
        let restored = GroupDraft::from_config(&config);
        assert_eq!(restored.id, 5);
        assert!(restored.stream_only);
        assert_eq!(restored.reference_source, Some(ReferenceSource::Manual));
        assert_eq!(restored.sizing, original.sizing);
        assert_eq!(restored.stream_width, "4640");
        assert_eq!(restored.stream_height, "2610");
        assert_eq!(restored.stream_diagonal, "31.5");
        assert_eq!(restored.stream_refresh, "119.88");
        assert_eq!(restored.stream_aspect_ratio_index, 4);
        assert_eq!(restored.stream_rotation_index, 2);
    }

    #[test]
    fn transitional_reference_seed_builds_real_geometry_and_keeps_unavailable_identity() {
        let config: crate::config::GroupConfig = serde_json::from_value(serde_json::json!({
            "id": 0,
            "route": { "kind": "mirror", "target_id": "target" },
            "reference_source": "manual",
            "manual_reference": { "width": 2560, "height": 1440, "diagonal_inches": 27.0 },
            "sizing_strategy": "rounded_scale"
        }))
        .unwrap();
        let mut groups = vec![GroupDraft::from_config(&config)];
        let draft = groups[0].validate(1).unwrap().to_config();
        assert!(draft.sizing.is_none());
        assert_eq!(
            draft.manual_reference.unwrap().width,
            config.manual_reference.unwrap().width
        );
        assert_eq!(draft.manual_reference.unwrap().diagonal_inches, 27.0);
        let target = display_option("target", "Target");
        super::refresh_group_sizing(&mut groups, std::slice::from_ref(&target));
        let complete = groups[0].validate(1).unwrap().to_config();
        assert!(complete.manual_reference.is_none());
        assert!(complete.sizing_strategy.is_none());
        assert_eq!(
            complete.sizing.unwrap().strategy,
            SizingStrategy::RoundedScale
        );
        assert_eq!(
            complete.sizing.unwrap().target.native_pixels.width,
            target.native_width
        );
        let reference = display_option("reference", "Reference");
        super::set_shared_reference(
            &mut groups,
            Some(ReferenceSource::Display(reference.id.clone())),
            Some(super::display_geometry(&reference, "Reference").unwrap()),
        );
        super::refresh_group_sizing(&mut groups, &[target.clone(), reference.clone()]);
        let saved = groups[0].sizing;
        super::refresh_group_sizing(&mut groups, std::slice::from_ref(&target));
        assert_eq!(groups[0].sizing, saved);
        assert!(
            super::validate_live_group_sizing(&groups, std::slice::from_ref(&target))
                .unwrap_err()
                .contains("reference")
        );
        let mut changed = reference;
        changed.native_width = 3840;
        super::refresh_group_sizing(&mut groups, &[target.clone(), changed.clone()]);
        assert_eq!(
            groups[0].sizing.unwrap().reference.native_pixels.width,
            3840
        );
        groups[0].target_id = Some(changed.id.clone());
        assert!(
            super::validate_live_group_sizing(&groups, &[target, changed])
                .unwrap_err()
                .contains("also selected")
        );
    }

    #[test]
    fn shared_reference_callbacks_preserve_groups_and_renumber_after_removal() {
        const CHILD: &str = "SBMS_SHARED_REFERENCE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let directory = std::env::temp_dir().join(format!(
                "sbms-shared-reference-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "shared_reference_callbacks_preserve_groups_and_renumber_after_removal",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("LOCALAPPDATA", &directory)
                .output()
                .unwrap();
            std::fs::remove_dir_all(&directory).unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use slint::{ComponentHandle, Model};
        use std::sync::{Arc, Mutex};
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .select()
            .unwrap();
        let ui = super::QuickAccess::new().unwrap();
        ui.set_max_group_count(16);
        let store = crate::config::ConfigProfileStore::default_store().unwrap();
        let profile = store.load_active().unwrap().profile;
        let mut next_reference = display_option("reference-b", "Reference B");
        next_reference.native_width = 3840;
        next_reference.native_height = 2160;
        let displays = Arc::new(Mutex::new(vec![
            display_option("reference-a", "Reference A"),
            display_option("target-a", "Target A"),
            display_option("target-b", "Target B"),
            next_reference,
        ]));
        let mut drafts = vec![GroupDraft::new(0), GroupDraft::new(3)];
        for draft in &mut drafts {
            draft.rendering.high_performance_sampling = Some(false);
        }
        drafts[0].target_id = Some("target-a".into());
        drafts[1].target_id = Some("target-b".into());
        drafts[1].sizing_strategy = SizingStrategy::RoundedScale;
        super::set_shared_reference(
            &mut drafts,
            Some(ReferenceSource::Display("reference-a".into())),
            None,
        );
        super::refresh_group_sizing(&mut drafts, &displays.lock().unwrap());
        let groups = Arc::new(Mutex::new(drafts));
        let active = Arc::new(Mutex::new(0));
        let tray = crate::win32_tray::TrayHandle::for_test();
        let overrides = Arc::new(Mutex::new(crate::config::DisplayOverrides::default()));
        let profile = Arc::new(Mutex::new(profile));
        let state = super::HandlerState::new(
            tray.clone(),
            displays.clone(),
            groups.clone(),
            active.clone(),
            overrides.clone(),
            profile.clone(),
        );
        super::hydrate_group(
            &ui,
            &tray,
            &displays.lock().unwrap(),
            &groups.lock().unwrap(),
            0,
        );
        super::register_geometry_handlers(&ui, &state);
        super::register_group_handlers(&ui, &state);
        // A single GPU preference belongs to the profile, not the selected group.
        ui.set_gpu_names(slint::ModelRc::new(slint::VecModel::from(vec![
            "Automatic".into(),
            "Test GPU".into(),
        ])));
        ui.set_gpu_ids(slint::ModelRc::new(slint::VecModel::from(vec![
            "".into(),
            "test-gpu-path".into(),
        ])));
        ui.set_selected_gpu(1);
        ui.invoke_gpu_selected();
        assert_eq!(
            store.load_active().unwrap().config.preferred_gpu.as_deref(),
            Some("test-gpu-path")
        );
        ui.invoke_tab_selected(1);
        assert_eq!(ui.get_preferred_gpu(), "test-gpu-path");
        ui.invoke_tab_selected(0);
        super::gpu::refresh_options(&ui);
        assert_eq!(
            ui.get_gpu_names()
                .row_data(ui.get_selected_gpu() as usize)
                .unwrap(),
            "Unavailable GPU"
        );
        assert_eq!(super::gpu::selection(&ui).as_deref(), Some("test-gpu-path"));
        ui.set_selected_gpu(0);
        ui.invoke_gpu_selected();
        assert!(store.load_active().unwrap().config.preferred_gpu.is_none());
        // The hidden GUI and tray share every active-group projection without
        // running a timer, including changes that do not carry an FPS sample.
        use crate::controller::ControllerEvent;
        use crate::win32_tray::TrayMonitor;
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let error_revision = Arc::new(AtomicU64::new(0));
        let pending_reload = Arc::new(AtomicBool::new(false));
        let pending_restart = Arc::new(AtomicBool::new(false));
        let assert_monitor = || {
            assert_eq!(
                tray.monitor(),
                TrayMonitor {
                    fps: ui.get_mapping_fps(),
                    valid: ui.get_mapping_fps_valid(),
                    running: ui.get_running(),
                    error: ui.get_mapping_fps_error(),
                    sunshine_failed: ui.get_stream_only() && ui.get_sunshine_state() == 3,
                    not_a_number: ui.get_mapping_fps_nan(),
                }
            );
        };
        let apply = |event| {
            super::apply_event(
                &ui,
                tray.clone(),
                &error_revision,
                (&displays, &overrides),
                (
                    &groups,
                    &active,
                    &profile,
                    &pending_reload,
                    &pending_restart,
                ),
                event,
            );
            assert_monitor();
        };
        let mapping_state = |state, running, error: &str| ControllerEvent::State {
            state,
            detail: String::new(),
            running,
            busy: false,
            error: error.into(),
            restart_available: false,
        };
        // Refresh completion uses the new mode once; cancellation and missing
        // original targets must never turn a late response into a mapping start.
        let starts = Arc::new(Mutex::new(Vec::new()));
        let started_rates = starts.clone();
        let refreshed_groups = groups.clone();
        ui.on_start_refreshed(move || {
            started_rates.lock().unwrap().push(
                refreshed_groups.lock().unwrap()[0]
                    .sizing
                    .unwrap()
                    .preferred_refresh_millihz,
            );
        });
        let original_displays = displays.lock().unwrap().clone();
        let mut refreshed = original_displays.clone();
        refreshed[1].maximum_refresh_millihz = Some(144_000);
        ui.set_start_refresh_pending(true);
        ui.set_busy(true);
        apply(ControllerEvent::Displays(refreshed.clone()));
        assert_eq!(*starts.lock().unwrap(), [Some(144_000)]);
        assert!(!ui.get_start_refresh_pending());
        assert!(!ui.get_busy());
        apply(ControllerEvent::Displays(refreshed.clone()));
        assert_eq!(starts.lock().unwrap().len(), 1);

        ui.set_start_refresh_pending(true);
        ui.set_busy(true);
        super::cancel_start_refresh(&ui);
        apply(ControllerEvent::Displays(refreshed.clone()));
        assert_eq!(starts.lock().unwrap().len(), 1);

        ui.set_start_refresh_pending(true);
        ui.set_busy(true);
        apply(ControllerEvent::Displays(
            refreshed
                .iter()
                .filter(|display| display.id != "target-a")
                .cloned()
                .collect(),
        ));
        assert_eq!(starts.lock().unwrap().len(), 1);
        assert!(!ui.get_start_refresh_pending());
        assert!(!ui.get_busy());
        assert!(
            ui.get_error_text()
                .contains("saved target screen is unavailable")
        );
        assert_eq!(
            groups.lock().unwrap()[0].target_id.as_deref(),
            Some("target-a")
        );

        ui.set_start_refresh_pending(true);
        ui.set_busy(true);
        apply(mapping_state("Stopped", false, "display discovery failed"));
        assert!(!ui.get_start_refresh_pending());
        apply(ControllerEvent::Displays(original_displays));
        assert_eq!(starts.lock().unwrap().len(), 1);
        assert!(!ui.window().is_visible());
        apply(mapping_state("Reconnecting", false, ""));
        assert!(
            !ui.window().is_visible(),
            "background recovery stays hidden"
        );
        apply(mapping_state("Running", true, ""));
        apply(ControllerEvent::Fps {
            id: 0,
            fps: Some(60),
        });
        apply(ControllerEvent::Fps {
            id: 3,
            fps: Some(120),
        });
        assert_eq!(tray.monitor().fps, 60);
        ui.invoke_tab_selected(1);
        assert_monitor();
        assert_eq!(tray.monitor().fps, 120);
        apply(ControllerEvent::Fps { id: 3, fps: None });
        assert!(!tray.monitor().valid);
        assert_eq!(groups.lock().unwrap()[0].telemetry.fps, Some(60));
        ui.invoke_tab_selected(0);
        assert_monitor();
        assert_eq!(tray.monitor().fps, 60);
        apply(ControllerEvent::Fps {
            id: 0,
            fps: Some(0),
        });
        assert!(tray.monitor().valid);
        assert_eq!(tray.monitor().fps, 0);
        apply(mapping_state("Degraded", true, "capture failed"));
        assert!(tray.monitor().error);
        apply(ControllerEvent::Fps {
            id: 0,
            fps: Some(60),
        });
        assert!(tray.monitor().error);
        apply(mapping_state("Running", true, ""));
        assert!(!tray.monitor().error);
        assert_eq!(tray.monitor().fps, 60);
        apply(mapping_state("Error", false, "mapping failed"));
        assert!(tray.monitor().error);
        // Exercise the actual expiry timer on both projections and every group.
        std::thread::sleep(std::time::Duration::from_millis(5_050));
        slint::platform::update_timers_and_animations();
        assert_monitor();
        assert!(!tray.monitor().error);
        assert!(
            groups
                .lock()
                .unwrap()
                .iter()
                .all(|group| !group.telemetry.runtime_error)
        );
        assert_eq!(ui.get_diagnostic_summary(), "mapping failed");
        apply(mapping_state("Stopped", false, ""));
        assert!(!tray.monitor().error);
        assert!(!tray.monitor().valid);
        let target_index = ui.get_selected_display();
        let stream_index = ui.get_display_ids().row_count() as i32 - 1;
        ui.set_selected_display(stream_index);
        ui.invoke_display_selected();
        assert_monitor();
        assert!(tray.monitor().not_a_number);
        apply(mapping_state("Running", true, ""));
        let sunshine_id = "{12345678-1234-1234-1234-123456789abc}";
        apply(ControllerEvent::Gpu {
            id: 0,
            name: Some("Actual GPU".into()),
        });
        assert_eq!(ui.get_actual_gpu(), "Actual GPU");
        apply(ControllerEvent::Gpu { id: 0, name: None });
        assert_eq!(ui.get_actual_gpu(), "");
        let group_ready = |display_id: Option<&str>| {
            ControllerEvent::GroupReady(crate::mapping::MappingGroupInfo {
                id: 0,
                mode: crate::session_gate::VirtualMode::default(),
                rotation: Rotation::Deg0,
                route: crate::mapping::MappingRoute::StreamOnly,
                source_id: String::new(),
                source_device_name: String::new(),
                sunshine_id: display_id.map(str::to_owned),
            })
        };
        let sunshine = |port, error: Option<&str>| ControllerEvent::Sunshine {
            id: 0,
            display_id: sunshine_id.into(),
            port,
            error: error.map(str::to_owned),
            retry_token: error.map(|_| 7),
        };
        apply(group_ready(None));
        assert_eq!(ui.get_sunshine_state(), 3);
        assert!(!ui.get_sunshine_retry_enabled());
        assert!(ui.get_sunshine_error().contains("display ID"));
        apply(group_ready(Some(sunshine_id)));
        assert_eq!(ui.get_sunshine_state(), 1);
        assert!(!ui.get_sunshine_retry_enabled());
        ui.invoke_tab_selected(1);
        let timeout = r"Sunshine did not open TCP port 47989 or 47990 within 20 seconds; see C:\ProgramData\SBMS\sunshine.log";
        apply(sunshine(None, Some(timeout)));
        assert_eq!(ui.get_sunshine_state(), 0);
        assert_eq!(ui.get_sunshine_error(), "");
        assert_eq!(ui.get_error_text(), "");
        assert!(!tray.monitor().error);
        assert!(!ui.get_sunshine_retry_enabled());
        assert_ne!(ui.get_state_detail(), "Ready to start");
        ui.invoke_tab_selected(0);
        assert_eq!(ui.get_sunshine_state(), 3);
        assert_eq!(ui.get_sunshine_error(), timeout);
        assert_eq!(
            ui.get_sunshine_error_summary(),
            "Sunshine did not open TCP port 47989 or 47990 within 20 seconds"
        );
        assert!(ui.get_sunshine_retry_enabled());
        assert_eq!(ui.get_sunshine_port(), 0);
        assert!(tray.monitor().error);
        assert!(!tray.monitor().not_a_number);
        // Recovery of either source must leave the other source's error visible.
        apply(mapping_state("Running", true, ""));
        assert!(tray.monitor().error);
        apply(sunshine(None, None));
        assert_eq!(ui.get_sunshine_state(), 1);
        assert_eq!(ui.get_sunshine_error(), "");
        assert!(!ui.get_sunshine_retry_enabled());
        assert!(!tray.monitor().error);
        apply(mapping_state("Degraded", true, "capture failed"));
        apply(sunshine(Some(48089), None));
        assert_eq!(ui.get_sunshine_state(), 2);
        assert_eq!(ui.get_sunshine_port(), 48089);
        assert!(tray.monitor().error);
        apply(mapping_state("Running", true, ""));
        assert!(!tray.monitor().error);
        assert!(tray.monitor().not_a_number);
        apply(mapping_state("Stopped", false, ""));
        apply(sunshine(None, Some("late event from stopped session")));
        assert_eq!(ui.get_sunshine_state(), 0);
        assert!(!ui.get_sunshine_retry_enabled());
        ui.set_selected_display(target_index);
        ui.invoke_display_selected();
        assert!(ui.get_geometry_configured());
        assert_eq!(ui.get_geometry_summary(), "2560 × 1440");
        assert_eq!(ui.get_geometry_summary_detail(), "Planned · 60 Hz");
        assert_monitor();
        assert!(!tray.monitor().not_a_number);
        assert!(!ui.get_high_performance_sampling());
        assert!(!ui.get_full_frame_copy());
        assert!(!ui.get_static_refresh());
        ui.set_high_performance_sampling(true);
        ui.set_static_refresh(true);
        ui.invoke_rendering_edited();
        ui.invoke_tab_selected(1);
        assert!(!ui.get_high_performance_sampling());
        assert!(!ui.get_static_refresh());
        ui.set_full_frame_copy(true);
        ui.invoke_rendering_edited();
        ui.invoke_tab_selected(0);
        assert!(ui.get_high_performance_sampling());
        assert!(ui.get_static_refresh());
        assert!(!ui.get_full_frame_copy());
        let selected = (0..ui.get_reference_ids().row_count())
            .find(|index| ui.get_reference_ids().row_data(*index).unwrap() == "reference-b")
            .unwrap();
        ui.set_selected_reference(selected as i32);
        ui.invoke_reference_selected();
        assert!(
            groups
                .lock()
                .unwrap()
                .iter()
                .all(|group| group.reference_source
                    == Some(ReferenceSource::Display("reference-b".into())))
        );
        assert_eq!(
            groups.lock().unwrap()[1].sizing.unwrap().strategy,
            SizingStrategy::RoundedScale
        );
        assert_eq!(
            groups.lock().unwrap()[1].target_id.as_deref(),
            Some("target-b")
        );
        ui.set_selected_reference(ui.get_reference_ids().row_count() as i32);
        ui.invoke_reference_selected();
        ui.invoke_open_manual_geometry();
        ui.set_reference_width("3840".into());
        ui.set_reference_height("2160".into());
        ui.set_reference_diagonal("27".into());
        ui.set_reference_aspect_ratio(4);
        ui.set_reference_rotation(2);
        ui.invoke_geometry_edited();
        assert!(ui.get_geometry_valid(), "{}", ui.get_geometry_error());
        ui.invoke_save_geometry();
        assert_eq!(ui.get_page(), super::QuickAccessPage::Main);
        let reference = groups.lock().unwrap()[0].reference_geometry.unwrap();
        assert_eq!(
            reference.aspect_ratio,
            Some(AspectRatio {
                width: 21,
                height: 9
            })
        );
        assert_eq!(reference.rotation, Rotation::Deg90);
        for _ in 0..6 {
            ui.invoke_add_group();
        }
        assert_eq!(groups.lock().unwrap().len(), 8);
        assert!(
            groups
                .lock()
                .unwrap()
                .iter()
                .all(|group| group.reference_geometry == Some(reference))
        );
        ui.invoke_tab_selected(1);
        assert_eq!(ui.get_reference_width(), "3840");
        assert_eq!(ui.get_reference_aspect_ratio(), 4);
        assert_eq!(ui.get_reference_rotation(), 2);
        ui.invoke_remove_group(0);
        assert_eq!(groups.lock().unwrap()[0].id, 3);
        assert_eq!(ui.get_tab_labels().row_data(0).unwrap(), "1");
        assert_eq!(ui.get_tab_labels().row_data(1).unwrap(), "2");
        let mut restored = super::loaded_groups(store.load_active().unwrap());
        super::refresh_group_sizing(&mut restored.groups, &displays.lock().unwrap());
        assert_eq!(restored.groups.len(), 7);
        assert!(
            restored
                .groups
                .iter()
                .all(|group| group.reference_geometry == Some(reference))
        );
        assert_eq!(restored.groups[0].target_id.as_deref(), Some("target-b"));
        assert!(restored.groups[0].rendering.full_frame_copy);
        assert_eq!(
            restored.groups[0].rendering.high_performance_sampling,
            Some(false)
        );
        assert!(!restored.groups[0].rendering.static_refresh);
        assert_eq!(
            restored.groups[0].sizing.unwrap().strategy,
            SizingStrategy::RoundedScale
        );

        // A failed read must survive UI edits and hydration until a good reload.
        // This child process uses a temporary LOCALAPPDATA, never the real profile.
        let saved = std::fs::read(store.path()).unwrap();
        std::fs::write(store.path(), b"{").unwrap();
        let read_error = store.load_active().unwrap_err().to_string();
        let fallback = super::load_group_config(&ui);
        assert_eq!(fallback.groups.len(), 1);
        assert!(ui.get_geometry_save_blocked());
        assert!(!ui.get_geometry_valid());
        ui.invoke_geometry_edited();
        ui.invoke_save_geometry();
        ui.invoke_rendering_edited();
        super::hydrate_group(
            &ui,
            &tray,
            &displays.lock().unwrap(),
            &groups.lock().unwrap(),
            *active.lock().unwrap(),
        );
        assert_eq!(ui.get_geometry_error(), read_error.as_str());
        assert!(!ui.get_geometry_valid());
        // Invalid drafts must not replace the original read error with validation.
        assert!(!super::persist_groups(&ui, &[], 0, &profile));
        assert!(!super::persist_validated_groups(&ui, &[], 0, &profile));
        assert_eq!(ui.get_geometry_error(), read_error.as_str());
        assert_eq!(std::fs::read(store.path()).unwrap(), b"{");
        let reload = || {
            super::apply_config_reload(
                &ui,
                &tray,
                &displays,
                &groups,
                &active,
                &profile,
                &error_revision,
            )
        };
        ui.set_geometry_save_blocked(false);
        ui.set_geometry_valid(true);
        assert!(!reload());
        assert!(ui.get_geometry_save_blocked());
        assert!(!ui.get_geometry_valid());
        assert_eq!(ui.get_geometry_error(), read_error.as_str());
        std::fs::write(store.path(), saved).unwrap();
        assert!(reload());
        assert!(!ui.get_geometry_save_blocked());
        assert!(ui.get_geometry_error().is_empty());
        assert!(ui.get_geometry_valid());
        assert!(super::persist_groups(
            &ui,
            &groups.lock().unwrap(),
            *active.lock().unwrap(),
            &profile,
        ));

        // Only unfinished stream groups remain: the transitional seed must carry
        // the full manual settings even when there is no sizing mirror left.
        while groups
            .lock()
            .unwrap()
            .iter()
            .any(|group| group.sizing.is_some())
        {
            ui.invoke_remove_group(0);
        }
        let restored = super::loaded_groups(store.load_active().unwrap());
        assert!(!restored.groups.is_empty());
        assert!(restored.groups.iter().all(|group| group.stream_only
            && group.sizing.is_none()
            && group.reference_geometry == Some(reference)));

        // Exercise the actual model: editing and resetting one row retain the
        // model instance and the other screen's draft, including invalid input.
        let screens = vec![display_option("a", "Alpha"), display_option("b", "Beta")];
        super::populate_screen_size_page(&ui, &screens, false);
        let row_model = ui.get_screen_size_rows();
        super::edit_screen_size_row(&ui, &screens, 0, "27".into(), 2);
        super::edit_screen_size_row(&ui, &screens, 1, "invalid".into(), 0);
        assert_eq!(row_model.row_data(0).unwrap().manual_inches, "27");
        assert!(!row_model.row_data(1).unwrap().error.is_empty());
        assert!(!ui.get_screen_size_valid());
        super::edit_screen_size_row(&ui, &screens, 0, "".into(), 0);
        let reset = row_model.row_data(0).unwrap();
        assert!(reset.manual_inches.is_empty());
        assert_eq!(reset.aspect_ratio, 0);
        assert_eq!(reset.effective_size, "527 × 296 mm");
        assert_eq!(row_model.row_data(1).unwrap().manual_inches, "invalid");
        super::populate_screen_size_page(&ui, &screens, false);
        assert!(
            ui.get_screen_size_rows()
                .iter()
                .all(|row| row.manual_inches.is_empty())
        );
        assert!(ui.get_screen_size_valid());
        ui.set_screen_size_error("Stored override file is invalid".into());
        ui.set_screen_size_save_blocked(true);
        super::populate_screen_size_page(&ui, &screens, true);
        assert_eq!(
            ui.get_screen_size_error(),
            "Stored override file is invalid"
        );
        assert!(!ui.get_screen_size_valid());
    }
}
