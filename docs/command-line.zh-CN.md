# 命令行

[English](command-line.md)

日常使用建议通过托盘完成。管理员终端中也可以使用相同的生命周期：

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

### Windows 桌面缩放

`sbms scale list` 列出所有活动显示器。JSON 中的 `percent` 表示当前缩放百分比，`supported` 列出该屏支持的档位。查询失败时返回 `error`。

```powershell
sbms scale list
# 将所有活动显示器统一设为 200%
sbms scale set 200
```

`set` 同时覆盖主屏、虚拟屏和被镜像的物理屏。只接受所有屏幕都支持的百分比，输入数字时不带百分号。任一屏幕无法查询或不支持该倍率时，所有屏幕保持原样。写入或回读失败时，命令会尝试恢复原倍率，并报告无法确认恢复的屏幕。

缩放立即生效，停止映射后不会自动还原。此命令使用未公开的 Windows 显示配置接口。若系统使用无法识别的自定义缩放，请在 Windows 显示设置中调整。

### 映射与配置

`sbms start` 通过后台托盘启动当前配置。单独运行开发版本时，将同一构建的 `sbms.exe` 和 `sbms-tray.exe` 放在同一目录。
`sbms stop` 等待窗口和显示拓扑恢复，空闲时返回 `mapping=not-running`。
`sbms list` 会列出 `--target` 所需的稳定显示器 ID。前台运行 `map` 时按
Enter，可以正常停止并完成恢复。映射计划最多可混合十六组本地镜像和纯串流
虚拟桌面。最多可以同时保存三套配置；导入、导出、激活和热加载接口见
[配置档案接口](configuration.md)。

`sbms gpus` 列出显卡名称、稳定适配器 ID 和当前会话的 LUID。配置或映射计划中的
`preferred_gpu` 使用稳定的 `id`；详见 [显卡偏好](configuration.md#gpu-preference)。
