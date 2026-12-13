use sbms::display::{Display, active_displays};
use std::error::Error;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_HEADER as Header, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo,
};

// Undocumented CCD source DPI packets. Offsets count Windows scale presets
// relative to the recommended preset, not percentage points.
const PRESETS: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[repr(C)]
#[derive(Default)]
struct Query {
    header: Header,
    min: i32,
    current: i32,
    max: i32,
}

#[repr(C)]
struct Change {
    header: Header,
    offset: i32,
}

fn query_header(display: &Display) -> Header {
    Header {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
        size: size_of::<Query>() as u32,
        adapterId: display.source.0,
        id: display.source.1,
    }
}

impl Query {
    fn read(display: &Display) -> Result<Self, String> {
        Self::read_source(query_header(display)).map_err(|e| format!("{}: {e}", display.id))
    }

    fn read_source(header: Header) -> Result<Self, String> {
        let mut q = Self {
            header,
            ..Default::default()
        };
        // SAFETY: the header is the first field of the full writable CCD packet.
        let status = unsafe { DisplayConfigGetDeviceInfo(&mut q.header) };
        if status != 0 {
            return Err(format!("cannot query scale (Windows error {status})"));
        }
        q.presets()?;
        Ok(q)
    }

    fn presets(&self) -> Result<&'static [u32], String> {
        let span = self.max.abs_diff(self.min) as usize;
        if self.min > 0
            || self.max < 0
            || span >= PRESETS.len()
            || !(self.min..=self.max).contains(&self.current)
        {
            return Err(format!(
                "unsupported or custom scaling (offsets {}, {}, {})",
                self.min, self.current, self.max
            ));
        }
        Ok(&PRESETS[..=span])
    }

    fn percent(&self) -> u32 {
        PRESETS[(self.current - self.min) as usize]
    }

    fn offset(&self, percent: u32) -> Result<i32, String> {
        let supported = self.presets()?;
        supported
            .iter()
            .position(|&p| p == percent)
            .map(|i| self.min + i as i32)
            .ok_or_else(|| format!("unsupported scale {percent}%, choose from {supported:?}"))
    }
}

fn set_all(
    sources: &[(&str, Query)],
    percent: u32,
    mut write: impl FnMut(usize, i32) -> Result<u32, String>,
) -> Result<(), String> {
    if sources.is_empty() {
        return Err("no active displays".into());
    }
    let mut changes = Vec::new();
    for (i, (id, q)) in sources.iter().enumerate() {
        let offset = q.offset(percent).map_err(|e| format!("{id}: {e}"))?;
        if offset != q.current {
            changes.push((i, offset));
        }
    }

    for (step, &(i, offset)) in changes.iter().enumerate() {
        let error = match write(i, offset) {
            Ok(actual) if actual == percent => continue,
            Ok(actual) => format!("requested {percent}%, Windows reported {actual}%"),
            Err(e) => e,
        };
        let mut message = format!("{}: {error}", sources[i].0);
        // A failed readback may follow a successful write. Include this source.
        for &(j, _) in changes[..=step].iter().rev() {
            let (id, q) = &sources[j];
            if write(j, q.current) != Ok(q.percent()) {
                message.push_str(&format!(", could not verify rollback for {id}"));
            }
        }
        return Err(message);
    }
    Ok(())
}

pub(super) fn run(arguments: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = arguments.collect();
    match args.as_slice() {
        [cmd] if cmd == "list" => {
            let mut rows = Vec::new();
            for display in active_displays()? {
                let mut row = serde_json::json!({"id":display.id,"device":display.device_name,
                    "primary":display.primary,"virtual":display.virtual_display});
                match Query::read(&display) {
                    Ok(q) => {
                        row["percent"] = q.percent().into();
                        row["supported"] = serde_json::json!(q.presets()?);
                    }
                    Err(error) => row["error"] = error.into(),
                }
                rows.push(row);
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        [cmd, value] if cmd == "set" => {
            let percent = value.parse::<u32>()?;
            let displays = active_displays()?;
            let mut sources = Vec::new();
            for (i, d) in displays.iter().enumerate() {
                // Cloned monitors share one Windows desktop and one DPI setting.
                if !displays[..i].iter().any(|other| other.source == d.source) {
                    sources.push((d.id.as_str(), Query::read(d)?));
                }
            }
            set_all(&sources, percent, |i, offset| {
                let source = sources[i].1.header;
                let change = Change {
                    header: Header {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                        size: size_of::<Change>() as u32,
                        ..source
                    },
                    offset,
                };
                // SAFETY: the header begins a repr(C) packet of the declared size.
                let status = unsafe { DisplayConfigSetDeviceInfo(&change.header) };
                if status != 0 {
                    return Err(format!("Windows error {status}"));
                }
                Ok(Query::read_source(source)?.percent())
            })?;
            println!("displays={}\tpercent={percent}", displays.len());
        }
        _ => super::usage(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screens() -> [(&'static str, Query); 3] {
        [
            ("physical", -1, 0, 4),
            ("primary", -4, 0, 4),
            ("virtual", -2, 1, 6),
        ]
        .map(|(id, min, current, max)| {
            (
                id,
                Query {
                    min,
                    current,
                    max,
                    ..Default::default()
                },
            )
        })
    }

    #[test]
    fn preflight_checks_all_screens_before_writing() {
        let mut screens = screens();
        screens[2].1.max = 1;
        assert!(
            set_all(&screens, 200, |_, _| panic!("unexpected write"))
                .unwrap_err()
                .contains("virtual")
        );
    }

    #[test]
    fn uses_individual_offsets_and_skips_unchanged_screens() {
        let mut writes = Vec::new();
        set_all(&screens(), 200, |i, offset| {
            writes.push((i, offset));
            Ok(200)
        })
        .unwrap();
        assert_eq!(writes, [(0, 3), (2, 2)]);
    }

    #[test]
    fn rolls_back_in_reverse_order_on_readback_mismatch() {
        let mut writes = Vec::new();
        let error = set_all(&screens(), 200, |i, offset| {
            writes.push((i, offset));
            Ok([200, 175, 175, 125][writes.len() - 1])
        })
        .unwrap_err();
        assert!(error.contains("virtual"));
        assert!(!error.contains("rollback"));
        assert_eq!(writes, [(0, 3), (2, 2), (2, 1), (0, 0)]);
    }

    #[test]
    fn relative_presets_skip_275_and_reject_unsupported_values() {
        let q = Query {
            min: -4,
            current: 3,
            max: 4,
            ..Default::default()
        };
        assert_eq!(q.percent(), 300);
        assert_eq!(q.offset(100).unwrap(), -4);
        assert_eq!(q.offset(200).unwrap(), 0);
        assert_eq!(q.offset(300).unwrap(), 3);
        assert_eq!(q.offset(350).unwrap(), 4);
        assert!(q.offset(275).is_err());
        assert!(q.offset(400).is_err());
    }

    #[test]
    fn reject_unknown_ranges_and_custom_offsets() {
        for (min, current, max) in [
            (-1, 123456, 5),
            (-1, 0, 11),
            (1, 1, 3),
            (i32::MIN, 0, i32::MAX),
        ] {
            assert!(
                Query {
                    min,
                    current,
                    max,
                    ..Default::default()
                }
                .presets()
                .is_err()
            );
        }
    }
}
