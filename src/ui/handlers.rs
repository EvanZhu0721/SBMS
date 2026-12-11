use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::thread;

use crate::config::{ConfigProfiles, DisplayOverrideStore, DisplayOverrides};
use crate::controller::{ControllerSender, DisplayOption};
use crate::diagnostics::{self, Level};
use crate::limits::MAX_OUTPUTS;

use super::*;

#[derive(Clone)]
pub(super) struct HandlerState {
    tray: TrayHandle,
    displays: Arc<Mutex<Vec<DisplayOption>>>,
    groups: Arc<Mutex<Vec<GroupDraft>>>,
    active_group: Arc<Mutex<usize>>,
    display_overrides: Arc<Mutex<DisplayOverrides>>,
    profile_revision: Arc<Mutex<ProfileRevision>>,
}

impl HandlerState {
    pub(super) fn new(
        tray: TrayHandle,
        displays: Arc<Mutex<Vec<DisplayOption>>>,
        groups: Arc<Mutex<Vec<GroupDraft>>>,
        active_group: Arc<Mutex<usize>>,
        display_overrides: Arc<Mutex<DisplayOverrides>>,
        profile_revision: Arc<Mutex<ProfileRevision>>,
    ) -> Self {
        Self {
            tray,
            displays,
            groups,
            active_group,
            display_overrides,
            profile_revision,
        }
    }
}

pub(super) fn register_lifecycle_handlers(
    flyout: &QuickAccess,
    sender: &ControllerSender,
    state: &HandlerState,
    error_revision: &Arc<AtomicU64>,
    cli_waiters: &CliControlWaiters,
) {
    let flyout_weak = flyout.as_weak();
    flyout.on_dismiss(move || {
        if let Some(flyout) = flyout_weak.upgrade() {
            win32_flyout::stop_observing_outside_clicks();
            let _ = flyout.hide();
        }
    });
    flyout.window().on_close_requested(|| {
        win32_flyout::stop_observing_outside_clicks();
        slint::CloseRequestResponse::HideWindow
    });

    let refresh_sender = sender.clone();
    let flyout_weak = flyout.as_weak();
    let refresh_state = state.clone();
    flyout.on_start(move || {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        if ui.get_geometry_save_blocked() || ui.get_running() || ui.get_busy() {
            return;
        }
        let displays = refresh_state
            .displays
            .lock()
            .expect("display metadata poisoned");
        let mut groups = refresh_state.groups.lock().expect("group drafts poisoned");
        let active = *refresh_state
            .active_group
            .lock()
            .expect("active group poisoned");
        snapshot_group(&ui, &displays, &mut groups, active);
        ui.set_start_refresh_pending(true);
        ui.set_busy(true);
        ui.set_state("Starting".into());
        ui.set_state_detail("Reading display information…".into());
        ui.set_error_text("".into());
        refresh_sender.refresh();
    });

    let start_sender = sender.clone();
    let flyout_weak = flyout.as_weak();
    let start_state = state.clone();
    flyout.on_start_refreshed(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_geometry_save_blocked() || ui.get_running() || ui.get_busy() {
                return;
            }
            let displays = start_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            let mut groups = start_state.groups.lock().expect("group drafts poisoned");
            let active = *start_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            refresh_group_sizing(&mut groups, &displays);
            if let Err(error) = validate_live_group_sizing(&groups, &displays) {
                ui.set_error_text(error.into());
                ui.set_state_detail("Mapping plan needs attention".into());
                return;
            }
            let validated = match validate_group_drafts(&groups) {
                Ok(validated) => validated,
                Err(error) => {
                    surface_persistence_error(&ui, &error);
                    return;
                }
            };
            if !persist_validated_groups(&ui, &validated, active, &start_state.profile_revision) {
                return;
            }
            match build_mapping_plan(&validated) {
                Ok(mut plan) => {
                    plan.preferred_gpu = gpu::selection(&ui);
                    for group in groups.iter_mut() {
                        group.reset_telemetry();
                    }
                    project_group_telemetry(&ui, &start_state.tray, &groups, active);
                    ui.set_busy(true);
                    ui.set_state("Starting".into());
                    ui.set_state_detail("Creating virtual display…".into());
                    start_sender.start(plan);
                }
                Err(error) => {
                    ui.set_error_text(error.as_str().into());
                    ui.set_state_detail("Mapping plan needs attention".into());
                }
            }
        }
    });

    let stop_sender = sender.clone();
    let flyout_weak = flyout.as_weak();
    let stop_waiters = cli_waiters.clone();
    flyout.on_stop(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_start_refresh_pending() {
                stop_waiters.finish_start(MappingControlResponse::Failed {
                    message: "Mapping start was cancelled".into(),
                });
            }
            cancel_start_refresh(&ui);
        }
        stop_sender.stop();
    });
    let restart_sender = sender.clone();
    let flyout_weak = flyout.as_weak();
    flyout.on_restart_mapping(move || {
        if let Some(ui) = flyout_weak.upgrade()
            && !ui.get_geometry_save_blocked()
        {
            restart_sender.restart_mapping();
        }
    });

    let flyout_weak = flyout.as_weak();
    let display_settings_error_revision = error_revision.clone();
    flyout.on_open_display_settings(move || {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        if let Err(error) = open_display_settings() {
            diagnostics::log(
                Level::Warn,
                "ui",
                "open-display-settings",
                None,
                error.as_str(),
            );
            surface_transient_error(&ui, &display_settings_error_revision, &error);
        }
    });

    let flyout_weak = flyout.as_weak();
    let retry_state = state.clone();
    let retry_sender = sender.clone();
    flyout.on_retry_sunshine(move || {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        if !ui.get_running() || ui.get_busy() {
            return;
        }
        let groups = retry_state.groups.lock().expect("group drafts poisoned");
        let active = *retry_state
            .active_group
            .lock()
            .expect("active group poisoned");
        if let Some(group) = groups.get(active)
            && group.stream_only
            && let SunshineState::Failed {
                retry_token: Some(token),
                ..
            } = group.telemetry.sunshine_state
        {
            retry_sender.retry_sunshine(group.id, token);
        }
    });

    let flyout_weak = flyout.as_weak();
    let sunshine_state = state.clone();
    let sunshine_error_revision = error_revision.clone();
    flyout.on_open_sunshine_panel(move || {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        let groups = sunshine_state.groups.lock().expect("group drafts poisoned");
        let active = *sunshine_state
            .active_group
            .lock()
            .expect("active group poisoned");
        let Some(SunshineState::Ready(port)) = groups
            .get(active)
            .filter(|group| group.stream_only)
            .map(|group| &group.telemetry.sunshine_state)
        else {
            surface_transient_error(
                &ui,
                &sunshine_error_revision,
                "This Sunshine instance is not ready yet",
            );
            return;
        };
        let port = *port;
        drop(groups);
        if let Err(error) = open_sunshine_panel(port) {
            diagnostics::log(
                Level::Warn,
                "ui",
                "open-sunshine-panel",
                None,
                error.as_str(),
            );
            surface_transient_error(&ui, &sunshine_error_revision, &error);
        }
    });
}

pub(super) fn register_profile_handlers(
    flyout: &QuickAccess,
    sender: &ControllerSender,
    state: &HandlerState,
    error_revision: &Arc<AtomicU64>,
    pending_config_reload: &Arc<AtomicBool>,
    pending_profile_restart: &Arc<AtomicBool>,
) {
    {
        let ui = flyout.as_weak();
        let state = state.clone();
        flyout.on_create_profile(move |name| {
            let name = name.trim().to_string();
            let state = state.clone();
            spawn_profile_write(
                ui.clone(),
                "create profile",
                move || {
                    let store = ConfigProfileStore::default_store().map_err(|e| e.to_string())?;
                    let (snapshot, _) = store
                        .duplicate_active(&name, true)
                        .map_err(|e| e.to_string())?;
                    let profiles = store.list().map_err(|e| e.to_string())?;
                    Ok((snapshot, profiles))
                },
                move |_ui, snapshot| {
                    *state
                        .profile_revision
                        .lock()
                        .expect("config profile revision poisoned") = snapshot.profile;
                },
            );
        });
    }

    {
        let ui = flyout.as_weak();
        let state = state.clone();
        flyout.on_rename_profile(move |old_name, new_name| {
            let old_name = old_name.to_string();
            let new_name = new_name.trim().to_string();
            let state = state.clone();
            spawn_profile_write(
                ui.clone(),
                "rename profile",
                move || {
                    let store = ConfigProfileStore::default_store().map_err(|e| e.to_string())?;
                    let (snapshot, active) = store
                        .rename(&old_name, &new_name)
                        .map_err(|e| e.to_string())?;
                    let profiles = store.list().map_err(|e| e.to_string())?;
                    Ok(((snapshot, active), profiles))
                },
                move |_ui, (snapshot, active)| {
                    if active {
                        *state
                            .profile_revision
                            .lock()
                            .expect("config profile revision poisoned") = snapshot.profile;
                    }
                },
            );
        });
    }

    {
        let ui = flyout.as_weak();
        let sender = sender.clone();
        let state = state.clone();
        let error_revision = error_revision.clone();
        let pending_config_reload = pending_config_reload.clone();
        let pending_profile_restart = pending_profile_restart.clone();
        flyout.on_delete_profile(move |name| {
            let name = name.to_string();
            let sender = sender.clone();
            let state = state.clone();
            let error_revision = error_revision.clone();
            let pending_config_reload = pending_config_reload.clone();
            let pending_profile_restart = pending_profile_restart.clone();
            spawn_profile_write(
                ui.clone(),
                "delete profile",
                move || {
                    let store = ConfigProfileStore::default_store().map_err(|e| e.to_string())?;
                    let outcome = store
                        .delete_with_fallback(&name)
                        .map_err(|e| e.to_string())?;
                    let profiles = store.list().map_err(|e| e.to_string())?;
                    Ok((outcome, profiles))
                },
                move |ui, outcome| {
                    if outcome.active_changed {
                        reload_or_restart_profile(
                            ui,
                            &sender,
                            &state,
                            &error_revision,
                            &pending_config_reload,
                            &pending_profile_restart,
                        );
                    }
                },
            );
        });
    }

    {
        let ui = flyout.as_weak();
        let sender = sender.clone();
        let state = state.clone();
        let error_revision = error_revision.clone();
        let pending_config_reload = pending_config_reload.clone();
        let pending_profile_restart = pending_profile_restart.clone();
        flyout.on_activate_profile(move |name| {
            let name = name.to_string();
            let sender = sender.clone();
            let state = state.clone();
            let error_revision = error_revision.clone();
            let pending_config_reload = pending_config_reload.clone();
            let pending_profile_restart = pending_profile_restart.clone();
            spawn_profile_write(
                ui.clone(),
                "switch profile",
                move || {
                    let store = ConfigProfileStore::default_store().map_err(|e| e.to_string())?;
                    let snapshot = store.activate(&name).map_err(|e| e.to_string())?;
                    let profiles = store.list().map_err(|e| e.to_string())?;
                    Ok((snapshot, profiles))
                },
                move |ui, _snapshot| {
                    reload_or_restart_profile(
                        ui,
                        &sender,
                        &state,
                        &error_revision,
                        &pending_config_reload,
                        &pending_profile_restart,
                    );
                },
            );
        });
    }
}

fn spawn_profile_write<T, Operation, Completion>(
    ui: slint::Weak<QuickAccess>,
    action: &'static str,
    operation: Operation,
    completion: Completion,
) where
    T: Send + 'static,
    Operation: FnOnce() -> Result<(T, ConfigProfiles), String> + Send + 'static,
    Completion: FnOnce(&QuickAccess, T) + Send + 'static,
{
    let Some(strong_ui) = ui.upgrade() else {
        return;
    };
    if strong_ui.get_profile_saving() {
        return;
    }
    strong_ui.set_error_text("".into());
    let generation = begin_profile_save(&strong_ui);
    drop(strong_ui);

    thread::spawn(move || {
        let result = operation();
        let callback_ui = ui.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || {
            let Some(strong_ui) = callback_ui.upgrade() else {
                return;
            };
            match result {
                Ok((value, profiles)) => {
                    project_profiles(&strong_ui, &profiles);
                    completion(&strong_ui, value);
                    finish_profile_save(callback_ui.clone(), generation, true);
                }
                Err(error) => {
                    diagnostics::log(Level::Warn, "config", action, None, &error);
                    strong_ui.set_error_text(format!("Couldn’t {action}: {error}").into());
                    finish_profile_save(callback_ui.clone(), generation, false);
                }
            }
        }) {
            diagnostics::log(
                Level::Warn,
                "config",
                "profile-ui-dispatch",
                None,
                error.to_string(),
            );
        }
    });
}

fn reload_or_restart_profile(
    ui: &QuickAccess,
    sender: &ControllerSender,
    state: &HandlerState,
    error_revision: &Arc<AtomicU64>,
    pending_config_reload: &Arc<AtomicBool>,
    pending_profile_restart: &Arc<AtomicBool>,
) {
    cancel_start_refresh(ui);
    if ui.get_running() || ui.get_busy() {
        pending_config_reload.store(true, Ordering::Release);
        pending_profile_restart.store(true, Ordering::Release);
        sender.stop();
        return;
    }
    apply_config_reload(
        ui,
        &state.tray,
        &state.displays,
        &state.groups,
        &state.active_group,
        &state.profile_revision,
        error_revision,
    );
}

pub(super) fn register_geometry_handlers(flyout: &QuickAccess, state: &HandlerState) {
    let weak = flyout.as_weak();
    flyout.on_refresh_gpus(move || {
        if let Some(ui) = weak.upgrade() {
            gpu::refresh_options(&ui);
        }
    });
    let weak = flyout.as_weak();
    let gpu_state = state.clone();
    flyout.on_gpu_selected(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if ui.get_running() || ui.get_busy() || ui.get_geometry_save_blocked() {
            gpu::refresh_options(&ui);
            return;
        }
        let Some(id) = ui.get_gpu_ids().row_data(ui.get_selected_gpu() as usize) else {
            return;
        };
        let previous = ui.get_preferred_gpu();
        ui.set_preferred_gpu(id);
        let groups = gpu_state.groups.lock().expect("group drafts poisoned");
        let active = *gpu_state
            .active_group
            .lock()
            .expect("active group poisoned");
        if !persist_groups(&ui, &groups, active, &gpu_state.profile_revision) {
            ui.set_preferred_gpu(previous);
            gpu::refresh_options(&ui);
        }
    });
    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_rendering_edited(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_running() || ui.get_busy() {
                return;
            }
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
            let active = *callback_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            persist_groups(&ui, &groups, active, &callback_state.profile_revision);
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_display_selected(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            let selected_id = selected_display_id(&ui, ui.get_selected_display());
            ui.set_stream_only(selected_id.as_deref() == Some(STREAM_ONLY_ID));
            let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
            let active = *callback_state
                .active_group
                .lock()
                .expect("active group poisoned");
            let previous_reference = groups
                .first()
                .and_then(|group| group.reference_source.clone());
            if let Some(group) = groups.get_mut(active) {
                group.stream_only = ui.get_stream_only();
                group.target_id = (!group.stream_only).then_some(selected_id).flatten();
            }
            rebuild_reference_options(&ui, &displays, &groups, previous_reference);
            update_reference_action(&ui, &displays);
            snapshot_group(&ui, &displays, &mut groups, active);
            hydrate_group(&ui, &callback_state.tray, &displays, &groups, active);
            persist_groups(&ui, &groups, active, &callback_state.profile_revision);
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_reference_selected(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            update_reference_action(&ui, &displays);
            if ui.get_stream_only() {
                validate_stream_fields(&ui, &displays);
            }
            let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
            let active = *callback_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            hydrate_group(&ui, &callback_state.tray, &displays, &groups, active);
            persist_groups(&ui, &groups, active, &callback_state.profile_revision);
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_strategy_selected(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            if ui.get_page() == QuickAccessPage::Geometry {
                update_geometry_preview(&ui, &displays);
            } else {
                if ui.get_stream_only() {
                    validate_stream_fields(&ui, &displays);
                }
                let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
                let active = *callback_state
                    .active_group
                    .lock()
                    .expect("active group poisoned");
                snapshot_group(&ui, &displays, &mut groups, active);
                hydrate_group(&ui, &callback_state.tray, &displays, &groups, active);
                persist_groups(&ui, &groups, active, &callback_state.profile_revision);
            }
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_calculate_geometry(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            calculate_geometry(&ui, &displays);
            if !ui.get_geometry_valid() {
                return;
            }
            let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
            let active = *callback_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            update_tab_projection(&ui, &groups, active);
            persist_groups(&ui, &groups, active, &callback_state.profile_revision);
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_displays = state.displays.clone();
    flyout.on_open_manual_geometry(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_page(QuickAccessPage::Geometry);
            let displays = callback_displays.lock().expect("display metadata poisoned");
            update_geometry_preview(&ui, &displays);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    flyout.on_close_geometry(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_page(QuickAccessPage::Main);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_displays = state.displays.clone();
    flyout.on_geometry_edited(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_displays.lock().expect("display metadata poisoned");
            update_geometry_preview(&ui, &displays);
        }
    });

    let flyout_weak = flyout.as_weak();
    let callback_state = state.clone();
    flyout.on_save_geometry(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = callback_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            calculate_geometry(&ui, &displays);
            if !ui.get_geometry_valid() {
                return;
            }
            let mut groups = callback_state.groups.lock().expect("group drafts poisoned");
            let active = *callback_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            update_tab_projection(&ui, &groups, active);
            if persist_groups(&ui, &groups, active, &callback_state.profile_revision) {
                ui.set_page(QuickAccessPage::Main);
                reposition_after_layout(ui.as_weak());
            }
        }
    });
}

pub(super) fn register_stream_handlers(flyout: &QuickAccess, state: &HandlerState) {
    let flyout_weak = flyout.as_weak();
    let stream_displays = state.displays.clone();
    flyout.on_open_stream_config(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            update_stream_suggestions(&ui);
            let displays = stream_displays.lock().expect("display metadata poisoned");
            update_reference_action(&ui, &displays);
            validate_stream_fields(&ui, &displays);
            ui.set_page(QuickAccessPage::Stream);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    flyout.on_close_stream_config(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_page(QuickAccessPage::Main);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    let stream_displays = state.displays.clone();
    flyout.on_stream_edited(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            update_stream_suggestions(&ui);
            let displays = stream_displays.lock().expect("display metadata poisoned");
            update_reference_action(&ui, &displays);
            validate_stream_fields(&ui, &displays);
        }
    });

    let flyout_weak = flyout.as_weak();
    let stream_state = state.clone();
    flyout.on_save_stream_config(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = stream_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            if validate_stream_fields(&ui, &displays).is_none() {
                return;
            }
            let mut groups = stream_state.groups.lock().expect("group drafts poisoned");
            let active = *stream_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, active);
            update_tab_projection(&ui, &groups, active);
            if persist_groups(&ui, &groups, active, &stream_state.profile_revision) {
                ui.set_page(QuickAccessPage::Main);
                reposition_after_layout(ui.as_weak());
            }
        }
    });
}

pub(super) fn register_screen_size_handlers(
    flyout: &QuickAccess,
    sender: &ControllerSender,
    state: &HandlerState,
    override_store: &DisplayOverrideStore,
) {
    let flyout_weak = flyout.as_weak();
    let screen_displays = state.displays.clone();
    let screen_sender = sender.clone();
    flyout.on_open_screen_size(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_running() || ui.get_busy() {
                return;
            }
            let displays = screen_displays.lock().expect("display metadata poisoned");
            populate_screen_size_page(&ui, &displays, false);
            ui.set_page(QuickAccessPage::ScreenSize);
            screen_sender.refresh();
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    flyout.on_close_screen_size(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_page(QuickAccessPage::Main);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    let screen_displays = state.displays.clone();
    flyout.on_screen_size_edited(move |index, manual_inches, aspect_ratio| {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_running() || ui.get_busy() || ui.get_screen_size_save_blocked() {
                return;
            }
            let displays = screen_displays.lock().expect("display metadata poisoned");
            edit_screen_size_row(&ui, &displays, index, manual_inches, aspect_ratio);
        }
    });

    let flyout_weak = flyout.as_weak();
    let screen_displays = state.displays.clone();
    flyout.on_reset_screen_size(move |index| {
        if let Some(ui) = flyout_weak.upgrade() {
            if ui.get_running() || ui.get_busy() || ui.get_screen_size_save_blocked() {
                return;
            }
            let displays = screen_displays.lock().expect("display metadata poisoned");
            edit_screen_size_row(&ui, &displays, index, "".into(), 0);
        }
    });

    let flyout_weak = flyout.as_weak();
    let screen_displays = state.displays.clone();
    flyout.on_screen_refresh_edited(move |index, refresh| {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        if ui.get_running() || ui.get_busy() || ui.get_screen_size_save_blocked() {
            return;
        }
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let rows = ui.get_screen_size_rows();
        let Some(mut row) = rows.row_data(index) else {
            return;
        };
        let displays = screen_displays.lock().expect("display metadata poisoned");
        let Some(display) = displays
            .iter()
            .find(|display| row.display_id.eq_ignore_ascii_case(&display.id))
        else {
            return;
        };
        row.manual_refresh = refresh;
        update_screen_size_row_preview(display, &mut row);
        rows.set_row_data(index, row);
        update_screen_size_validity(&ui);
    });

    let reread_sender = sender.clone();
    let flyout_weak = flyout.as_weak();
    flyout.on_reread_screen_size(move || {
        if let Some(ui) = flyout_weak.upgrade()
            && !ui.get_running()
            && !ui.get_busy()
        {
            reread_sender.refresh();
        }
    });

    let flyout_weak = flyout.as_weak();
    let screen_state = state.clone();
    let screen_store = override_store.clone();
    flyout.on_save_screen_size(move || {
        let Some(ui) = flyout_weak.upgrade() else {
            return;
        };
        if ui.get_running() || ui.get_busy() || ui.get_screen_size_save_blocked() {
            return;
        }
        let mut displays = screen_state
            .displays
            .lock()
            .expect("display metadata poisoned");
        let rows = ui.get_screen_size_rows().iter().collect::<Vec<_>>();
        let mut overrides = screen_state
            .display_overrides
            .lock()
            .expect("display overrides poisoned");
        if let Err(error) =
            screen_size_override_candidate(&overrides, &displays, &rows).and_then(|candidate| {
                persist_then_commit_display_overrides(&mut overrides, candidate, |candidate| {
                    screen_store
                        .save(candidate)
                        .map_err(|error| error.to_string())
                })
            })
        {
            ui.set_screen_size_error(error.into());
            return;
        }
        apply_display_overrides(&mut displays, &overrides);
        let mut groups = screen_state.groups.lock().expect("group drafts poisoned");
        refresh_group_sizing(&mut groups, &displays);
        refresh_group_tab_details(&mut groups, &displays);
        let active = *screen_state
            .active_group
            .lock()
            .expect("active group poisoned");
        hydrate_group(&ui, &screen_state.tray, &displays, &groups, active);
        ui.set_page(QuickAccessPage::Main);
        reposition_after_layout(ui.as_weak());
    });
}

fn persist_then_commit_display_overrides(
    current: &mut DisplayOverrides,
    candidate: DisplayOverrides,
    persist: impl FnOnce(&DisplayOverrides) -> Result<(), String>,
) -> Result<(), String> {
    persist(&candidate)?;
    *current = candidate;
    Ok(())
}

pub(super) fn register_group_handlers(flyout: &QuickAccess, state: &HandlerState) {
    let flyout_weak = flyout.as_weak();
    let tab_state = state.clone();
    flyout.on_tab_selected(move |index| {
        if let Some(ui) = flyout_weak.upgrade() {
            switch_group(
                &ui,
                &tab_state.tray,
                index,
                &tab_state.groups,
                &tab_state.active_group,
                &tab_state.displays,
                &tab_state.profile_revision,
            );
        }
    });

    let flyout_weak = flyout.as_weak();
    let wheel_state = state.clone();
    flyout.on_tab_wheel(move |delta| {
        if let Some(ui) = flyout_weak.upgrade() {
            let current = *wheel_state
                .active_group
                .lock()
                .expect("active group poisoned");
            let count = wheel_state
                .groups
                .lock()
                .expect("group drafts poisoned")
                .len();
            let next = if delta > 0 {
                (current + 1).min(count.saturating_sub(1))
            } else {
                current.saturating_sub(1)
            };
            switch_group(
                &ui,
                &wheel_state.tray,
                next as i32,
                &wheel_state.groups,
                &wheel_state.active_group,
                &wheel_state.displays,
                &wheel_state.profile_revision,
            );
        }
    });

    let flyout_weak = flyout.as_weak();
    let add_state = state.clone();
    flyout.on_add_group(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = add_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            let mut groups = add_state.groups.lock().expect("group drafts poisoned");
            let current = *add_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, current);
            if groups.len() >= MAX_OUTPUTS {
                return;
            }
            let id = (0..MAX_OUTPUTS as u32)
                .find(|id| groups.iter().all(|group| group.id != *id))
                .expect("mapping group capacity and ids diverged");
            let mut group = new_group_draft(id, &groups, &displays);
            group.tab_detail = group_tab_detail(&group, &displays);
            groups.push(group);
            refresh_group_sizing(&mut groups, &displays);
            let next = groups.len() - 1;
            *add_state
                .active_group
                .lock()
                .expect("active group poisoned") = next;
            hydrate_group(&ui, &add_state.tray, &displays, &groups, next);
            persist_groups(&ui, &groups, next, &add_state.profile_revision);
        }
    });

    let flyout_weak = flyout.as_weak();
    let remove_state = state.clone();
    flyout.on_remove_group(move |index| {
        if let Some(ui) = flyout_weak.upgrade() {
            let displays = remove_state
                .displays
                .lock()
                .expect("display metadata poisoned");
            let mut groups = remove_state.groups.lock().expect("group drafts poisoned");
            if groups.len() <= 1 || index < 0 || index as usize >= groups.len() {
                return;
            }
            let current = *remove_state
                .active_group
                .lock()
                .expect("active group poisoned");
            snapshot_group(&ui, &displays, &mut groups, current);
            let removed = index as usize;
            groups.remove(removed);
            let next = active_after_removal(current, removed, groups.len());
            *remove_state
                .active_group
                .lock()
                .expect("active group poisoned") = next;
            hydrate_group(&ui, &remove_state.tray, &displays, &groups, next);
            persist_groups(&ui, &groups, next, &remove_state.profile_revision);
        }
    });
}

pub(super) fn register_diagnostics_handlers(flyout: &QuickAccess) {
    let flyout_weak = flyout.as_weak();
    flyout.on_open_diagnostics(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            populate_diagnostics(&ui);
            ui.set_page(QuickAccessPage::Diagnostics);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    flyout.on_close_diagnostics(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_page(QuickAccessPage::Main);
            reposition_after_layout(ui.as_weak());
        }
    });

    let flyout_weak = flyout.as_weak();
    flyout.on_open_log_folder(move || {
        if let Some(ui) = flyout_weak.upgrade() {
            ui.set_diagnostic_action_error("".into());
            if let Err(error) = open_log_folder() {
                diagnostics::log(Level::Warn, "ui", "open-log-folder", None, error.as_str());
                ui.set_diagnostic_action_error(error.into());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::persist_then_commit_display_overrides;
    use crate::config::DisplayOverrides;
    use crate::geometry::AspectRatio;

    fn overrides_with(display_id: &str, diagonal_inches: f64) -> DisplayOverrides {
        let mut overrides = DisplayOverrides::default();
        overrides
            .upsert(
                display_id.into(),
                diagonal_inches,
                Some(AspectRatio {
                    width: 16,
                    height: 9,
                }),
            )
            .unwrap();
        overrides
    }

    #[test]
    fn display_override_commit_follows_persistence_result() {
        let mut current = overrides_with("display-a", 24.0);
        let original = current.clone();
        let candidate = overrides_with("display-a", 27.0);

        let result = persist_then_commit_display_overrides(&mut current, candidate, |_| {
            Err("disk full".into())
        });

        assert_eq!(result, Err("disk full".into()));
        assert_eq!(current, original);

        let mut current = overrides_with("display-a", 24.0);
        let candidate = overrides_with("display-a", 27.0);
        let expected = candidate.clone();

        persist_then_commit_display_overrides(&mut current, candidate, |persisted| {
            assert_eq!(persisted, &expected);
            Ok(())
        })
        .unwrap();

        assert_eq!(current, expected);
    }
}
