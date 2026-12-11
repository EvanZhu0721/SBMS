use super::*;

// Windows can restore a window's pre-migration monitor when a virtual display
// disappears, even after the user has moved that window onto a physical screen.
// Preserve the physical desktop separately from the virtual-source return list.
pub(crate) struct PhysicalWindowPreservation {
    pub(super) entries: Vec<PhysicalWindowSnapshot>,
}

pub(super) struct PhysicalWindowSnapshot {
    pub(super) window: WindowSnapshot,
    pub(super) display_id: String,
    pub(super) monitor: MONITORINFO,
    pub(super) normal_display_id: String,
    pub(super) normal_monitor: MONITORINFO,
    pub(super) observation: WindowObservation,
}

impl PhysicalWindowPreservation {
    pub(crate) fn capture(displays: &[Display]) -> Result<Self, String> {
        let mut entries = Vec::new();
        for display in displays.iter().filter(|display| !display.virtual_display) {
            let monitor = monitor_for_rect(display.rect, "preserved physical display")?;
            for window in enumerate_windows(monitor, true)? {
                if let Some(snapshot) = PhysicalWindowSnapshot::capture(window, display, displays)?
                {
                    entries.push(snapshot);
                }
            }
        }
        Ok(Self { entries })
    }

    pub(crate) fn restore(&self, displays: &[Display]) -> Result<(), String> {
        let mut errors = Vec::new();
        for saved in &self.entries {
            if !same_window(&saved.window) {
                continue;
            }
            let Some(display) = displays.iter().find(|display| {
                !display.virtual_display && display.id.eq_ignore_ascii_case(&saved.display_id)
            }) else {
                errors.push(describe(
                    &saved.window,
                    "preserved physical display is unavailable",
                ));
                continue;
            };
            let Some(normal_display) = displays.iter().find(|display| {
                !display.virtual_display
                    && display.id.eq_ignore_ascii_case(&saved.normal_display_id)
            }) else {
                errors.push(describe(
                    &saved.window,
                    "preserved normal-position display is unavailable",
                ));
                continue;
            };
            if let Err(error) = restore_physical_window(saved, display.rect, normal_display.rect) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl PhysicalWindowSnapshot {
    pub(super) fn capture(
        window: WindowSnapshot,
        display: &Display,
        displays: &[Display],
    ) -> Result<Option<Self>, String> {
        let Some(observation) = observe_window(&window)? else {
            return Ok(None);
        };
        let info = default_monitor(display.rect)?;
        let normal_display = displays
            .iter()
            .filter(|candidate| !candidate.virtual_display)
            .filter_map(|candidate| {
                let info = default_monitor(candidate.rect).ok()?;
                let rect =
                    screen_position(&window, observation.placement.rcNormalPosition, &info).ok()?;
                let overlap = intersection_area(rect, info.rcMonitor);
                (overlap > 0).then_some((overlap, candidate))
            })
            .max_by_key(|(overlap, _)| *overlap)
            .map(|(_, display)| display)
            .unwrap_or(display);
        log_window_state("physical-preserved", &window, Some(display.rect));
        Ok(Some(Self {
            window,
            display_id: display.id.clone(),
            monitor: info,
            normal_display_id: normal_display.id.clone(),
            normal_monitor: default_monitor(normal_display.rect)?,
            observation,
        }))
    }
}

pub(super) fn preserved_normal_position(
    saved: &PhysicalWindowSnapshot,
    current: &MONITORINFO,
) -> Result<RECT, String> {
    // WINDOWPLACEMENT uses workspace coordinates for ordinary windows. Convert
    // through screen coordinates before translating the physical monitor origin.
    let mut normal = saved.observation.placement.rcNormalPosition;
    if !saved.window.tool_window {
        normal = offset_rect(
            normal,
            saved.normal_monitor.rcWork.left - saved.normal_monitor.rcMonitor.left,
            saved.normal_monitor.rcWork.top - saved.normal_monitor.rcMonitor.top,
        )?;
    }
    normal = offset_rect(
        normal,
        current.rcMonitor.left - saved.normal_monitor.rcMonitor.left,
        current.rcMonitor.top - saved.normal_monitor.rcMonitor.top,
    )?;
    normal_position(&saved.window, normal, current)
}

pub(super) fn unchanged_minimized_geometry(
    saved: WindowObservation,
    current: WindowObservation,
) -> bool {
    // Removing a display can change the coordinate scale reported for the
    // minimized icon and the restore origin, even on an unmoved physical
    // monitor. The icon's screen rectangle and the far corner stay fixed.
    let before = saved.placement;
    let after = current.placement;
    let previous_icon = before.ptMinPosition;
    let icon = after.ptMinPosition;
    if !saved.iconic
        || !current.iconic
        || current.dpi != saved.dpi
        || current.outer != saved.outer
        || previous_icon.x >= -1
        || previous_icon.x != previous_icon.y
        || icon.x == previous_icon.x
        || icon.x >= -1
        || icon.x != icon.y
        || (icon.x, icon.y) != (current.outer.left, current.outer.top)
    {
        return false;
    }
    let a = before.rcNormalPosition;
    let b = after.rcNormalPosition;
    let before_scale = -i64::from(previous_icon.x);
    let after_scale = -i64::from(icon.x);
    // Either grid may be coarser. Half a pixel on that grid is the maximum
    // rounding error for two readings of the same origin.
    let same_coordinate = |old, new| {
        (i64::from(old) * after_scale - i64::from(new) * before_scale).abs()
            <= before_scale.max(after_scale) / 2
    };
    a.right > a.left
        && a.bottom > a.top
        && b.right > b.left
        && b.bottom > b.top
        && (a.right, a.bottom) == (b.right, b.bottom)
        && same_coordinate(a.left, b.left)
        && same_coordinate(a.top, b.top)
}

pub(super) fn restore_physical_window(
    saved: &PhysicalWindowSnapshot,
    target_rect: RECT,
    normal_target_rect: RECT,
) -> Result<(), String> {
    let entry = &saved.window;
    let Some(current) = observe_window(entry)? else {
        return Ok(());
    };
    let monitor = default_monitor(target_rect)?;
    let normal_monitor = default_monitor(normal_target_rect)?;
    let normal = preserved_normal_position(saved, &normal_monitor)?;
    let expected = saved.observation;
    let state = if expected.iconic {
        WindowState::Minimized
    } else if expected.zoomed {
        WindowState::Maximized
    } else {
        WindowState::Normal
    };
    let outer = if expected.iconic || expected.zoomed {
        None
    } else {
        Some(offset_rect(
            expected.outer,
            monitor.rcMonitor.left - saved.monitor.rcMonitor.left,
            monitor.rcMonitor.top - saved.monitor.rcMonitor.top,
        )?)
    };
    let restore_maximized = windows::Win32::UI::WindowsAndMessaging::WPF_RESTORETOMAXIMIZED.0;
    let goal = WindowGoal {
        state,
        monitor: Some(monitor.rcMonitor),
        // Minimized windows may defer DPI messages until shown; their restored
        // position and state still have to belong to the preserved screen.
        dpi: if expected.iconic {
            None
        } else {
            Some(destination_dpi(entry, target_rect)?)
        },
        outer,
        normal: Some(normal),
        restore_to_maximized: Some(expected.placement.flags.0 & restore_maximized != 0),
        ..WindowGoal::default()
    };
    let target = goal.current_monitor();
    if goal.matches(&current, target)
        || (saved.monitor.rcMonitor == monitor.rcMonitor
            && saved.normal_monitor.rcMonitor == normal_monitor.rcMonitor
            && saved.normal_monitor.rcWork == normal_monitor.rcWork
            && unchanged_minimized_geometry(expected, current)
            && WindowGoal {
                normal: None,
                ..goal
            }
            .matches(&current, target))
    {
        return Ok(());
    }
    log_window_state("physical-repair", entry, Some(monitor.rcMonitor));
    let requested = outer.unwrap_or(screen_position(entry, normal, &normal_monitor)?);
    execute_layout(entry, requested, &monitor, goal)?;
    log_window_state("physical-repaired", entry, Some(monitor.rcMonitor));
    Ok(())
}
