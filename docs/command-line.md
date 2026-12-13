# Command line

[简体中文](command-line.zh-CN.md)

The tray is the normal interface. The same lifecycle is also available from an
administrator terminal:

```powershell
sbms list
sbms gpus
sbms start
sbms stop
sbms map --target '<monitor-device-path>'
sbms plan validate examples\two-streams.json
sbms plan run examples\two-streams.json
sbms config list
sbms config show
sbms config import gaming .\gaming.json --activate
sbms config auto-map on
sbms config set-size '<monitor-device-path>' 27 16:9
sbms shutdown
```

### Windows desktop scaling

`sbms scale list` returns all active displays as JSON. Each entry contains the current scale in `percent` and the available percentages in `supported`, or an `error` if the query failed.

```powershell
sbms scale list
# Set all active displays to 200%
sbms scale set 200
```

`set` includes the primary display, virtual displays, and mirrored physical targets. Pass a percentage without the percent sign. If any display cannot be queried or does not support that percentage, nothing changes. If a write or verification fails, SBMS attempts to restore the original settings and reports any display whose restoration it cannot verify.

Changes apply immediately and persist after mapping stops. This command uses undocumented Windows display configuration interfaces. Use Windows Display Settings for unrecognized custom scaling.

### Mapping and configuration

`sbms start` starts the active profile through the background tray. When
running a separate build, keep `sbms.exe` and `sbms-tray.exe` together.
`sbms stop` waits for window and display restoration and reports
`mapping=not-running` when idle. `sbms list` prints the stable ID used by
`--target`. Press Enter to stop a
foreground session cleanly. A mapping plan can contain up to sixteen mirror and
stream-only groups. Up to three persistent configuration profiles can coexist;
see [Configuration profiles](configuration.md) for import, export,
activation and hot-reload interfaces.

`sbms gpus` lists GPU names, persistent adapter IDs and current-session LUIDs.
Use the persistent `id` for `preferred_gpu` in a profile or mapping plan;
see [GPU preference](configuration.md#gpu-preference).
