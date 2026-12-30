# 0.27.56 - Exact schematic state and native placement

- Compare a resolved complete BlockState for preview completion, layer advance and verification. Same block ID with a different facing/half/axis is a mismatch; an unloaded chunk or unknown state is not marked complete.
- Keep the ghost visible until an actual server world update, not a successful packet send. Reset confirmation caches on a new level or loaded schematic.
- Native Easy Place picks valid normal vanilla faces for axis blocks, single slabs, stairs, and selected wall-mounted/horizontal blocks; uses the real player yaw and clips the actual support face before sending. Double slabs/unsupported complex states may require manual interaction. No fake item or rotation, no special vanilla protocol encoding.
- The mod-server route checks live replaceable loaded blocks, actual eye and visibility, preserved material requirement and sends only a single target; failed unchanged writes refund the exact deducted slot if still unchanged. Does not overwrite existing wrong-state blocks.
- Verifier reports exact desired/actual state and unchecked unloaded/unknown cells.
- Both client and server paths compile; native unit tests cover exact state matching and supported face/height selection. Native tests 5/5, Windows warm WASM build 21.08 s, official three standard library linking/API/init/registration and 5131 ZIP files passed. HMOD SHA256 a181a50dc16350a434fc032fe515dc9e1acdcb4e2ef291a45798d4b995f3bf66. Real iOS gameplay/vanilla server placement, connected shapes and advanced accurate-placement protocol still need testing.

# 0.27.55 — Litematica 原版主菜单与简易放置第一阶段

原版参考：[基本操作](https://github.com/maruohon/litematica/wiki/Basic-Operations)、[Easy Place](https://github.com/maruohon/litematica/wiki/Easy-Place)。基于用户自己的 0.27.54 独立实现，不重写解析、投影模型、区域保存、材料清单或原有服务器搭建扩展。

- 恢复双列原版菜单的可达入口（已加载蓝图、放置配置、区域选择、渲染层、材料、配置、任务等）；独立搭建功能页保留原灵魂出窍、注视放置、一键搭建、箱子搭建等。控件和返回按钮始终处于已知左侧触控安全区域，修复小屏底部按钮被挤出、标题与返回重叠、自动放置范围与开关相同矩形的问题。原先同一管理器承担已加载蓝图与管理两个入口，未宣称所有原版二级页面完全重做。
- 默认关闭简易放置，显式开启后初次使用键必须真正瞄准可见、已加载、原生可替换的投影格。真实玩家位置和朝向（不是第三人称相机位置）作为射线来源；使用实际 key.use 状态，真正接管该次数的 Use Press/Held 防止原版重复操作，其他普通按键和攻击保持原生。松开、GUI、离开世界或调整位置会解除。原本不用按键的注视放置仍作为用户可单独选定的扩展模式。
- 按原生本地36格库存寻找真实所需物品，优先已有热键栏、其次利用单次原生 SWAP 将材料从背包移到空闲热键栏（若无空位则选当前槽），核对本机槽位回写并等待2tick 让原生选择同步；没有所需物品或原生事务失败不制造材料、不无限重试。严格模式只放准星命中的格，使用原有正常放置路径、触距、冷却、待服务器回写机制；不会替玩家拆除已有方块。
- 当前仍保留 0.27.54 的方块种类优先完成判定：同种方块但朝向等状态不同可能被现有检测隐藏；真正精准朝向、原版 verifier 错误状态分类、不同服务器明确支持的 accurate placement 协议以及各子页高保真细节是后续任务。没有伪造服务端权限或自动改服务器设置。实际 iOS 触控、选择/交换材料回写、复杂方块准确朝向和多人延迟仍需要实机验证。

本地 Windows 验证：首次 WASM 冷构建265.18秒；本次代码暖构建40.28秒，最终描述重打包8.55秒，最终 HMOD check、三套官方标准库、package link/API/init/registration 通过。3项原生测试通过（含移动端布局无重叠、新原生取材策略、原有投影写入回读），暖测试2.58秒。原5116个assets、5114 JSON及icon逐字节不变，9 Rust / 5131 ZIP条目，CRC/ID/manifest/WASM SHA512/Cargo.lock与源一致。最终 HMOD SHA256 1aa01088c678612058ea1c2167d64c0559d00dd85ec6fe555b7936a38d9b9664，内部 ID litematic_builder 不改。

本机 NCLR V2.2.1 / Rust 1.99.1，源依赖路径改为可由现有通用 CI 重写的相对 SDK 路径（不再依赖豆包旧绝对路径），正式构建使用独立stage与缓存。现有CI保留。

### 0.27.57 — render-layer ranges
Reference: original Litematica author’s Render Layers explanation at https://github.com/maruohon/litematica/discussions/520. All, single, above, below and inclusive range now use X/Y/Z of the transformed schematic. Local offsets are shown one-based and world coordinates follow the current placement. Textured run selection clips the actual run before distance sorting and budget counting; fallback boxes and verifier overlays clip consistently, and ghost hover, both Easy Place ray paths and native use-press arming use the same bounds. Auto-advance only applies to vertical single layers. Full-building actions (creative and chest build) refuse partial display modes instead of building outside the selected scope. Existing server preview persistence only supports all or single Y; other modes are local to the current schematic session and do not silently encode a false partial server state. No new keybind, server protocol or ID. Actual mobile UI and gameplay await testing.

Validation: seven native tests, official package check and all three runtime std-library links, package API initialization and registration passed. ZIP CRC 5131 entries, 5116 resources, 5114 JSON and 9 Rust files; packaged resources and Rust bytes match source/stage.

### 0.27.58 — Configuration categories and actual verifier classes

Reference: original pinned Litematica [GuiConfigs.java](https://github.com/maruohon/litematica/blob/afb3feb258aacdc52901217bec233e2bee880b21/src/main/java/fi/dy/masa/litematica/gui/GuiConfigs.java) and Configs.java at the same commit. Recreate the six original categories as compact two-row touch tabs: Generic/Easy Place, Info Overlays, Visuals, Colors, Hotkeys (explicitly read-only explanation, no unsupported rebinding), Render Layers (opens real range editor and returns to Config). Functional toggles separate schematic render, ghost block models/fallback geometry, verifier overlay, bounds/aim outline, block info strip and materials HUD. Disabled material HUD no longer intercepts input. A disabled block preview temporarily suspends Easy Place/hold arming rather than placing unseen ghosts. Actual aimed block metadata now shows orientation/properties or ID. Layer scroll belongs to placement/layer screens, not unrelated configuration tabs.

Original verifier classes are separated using actual resolved native BlockKey and BlockState: missing, wrong block, wrong state and extra; unknown states/unloaded remain unchecked. Source default ARGB missing #2C33B3E6, wrong block #4CFF3333, wrong state #4CFF9010, extra #4CFF4CE6; optional high-contrast preset for mobile readability. Existing bounded scanning/marker budgets remain. Configuration uses a small strictly validated native local file projection_view_v1.cfg, independent of server protocol and placement state; saved visibility, palette, transparency, hold/gaze and auto-layer preferences. Auto Place enable remains session-only; persisted config cannot arm placement. No server format, registry, asset or new independent key changed; full original Java option list/custom color editor/hotkey rebinding and persistence of additional range modes are not yet ported. Device UI/rendering and actual verify markers still require testing.

Validation: 9/9 native tests, WASM11.55s, official package/all3 std libs API/init/registration passed, 5131 ZIP CRC, 5116 resources/5114 JSON/9 Rust exact, manifest and WASM SHA512. HMOD SHA256 2e711b6922354ef348d1c0ea6bb7ff8f5d86106476d92cd716491d35d1985e5c; actual iOS UI testing pending.

### 0.27.59 - Per-world, per-dimension render ranges

Original reference: maruohon/litematica afb3feb258aacdc52901217bec233e2bee880b21, DataManager.java per-dimension render_range. Persist normalized local X/Y/Z range, mode and both endpoints in a separate LPR1 client file keyed by the actual save folder or server address and dimension. Exact key in file rejects a hash collision; unidentified sessions never write shared storage. Preserve all five modes on schematic reload/rotation, clamp to transformed bounds, and fall back to existing server single-Y restore only if there is no local range. Clear transient old placement and held/automatic placement actions on level change; disk errors preserve existing data. No network or registry changes; client-only placements still need explicit reload on return, and no stored preference enables Easy Place.

Validation: 10/10 native tests including 15 axis/mode round trips, cross-scope and malformed rejection, clamping and disarming; official WASM 19.63s, package/all 3 std libraries/API/init/registration passed; 5131 ZIP CRC, 5116 assets and 9 Rust sources exact, 5114 JSON parse. SHA256 e7eb14da7e1226489db0ff145878f524b81a0585c989867eb1e63143a24376f4. iOS session transitions and UI still require live testing.

### 0.27.60 - Retain requested render range across clipping

Fix regression in 0.27.59: when X 4-9 is temporarily displayed as 2-2 on a width-three model or rotation, the requested endpoints are preserved separately. Only real range edits or explicitly enabled auto-layer progress update requested state; untouched clipped endpoints stay intact, no-op boundary presses never dirty the file, defaults and legacy restoration do not overwrite storage. Preserve the LPR1 format, scope separation, errors and automatic placement disarmed on reload.

### 0.27.69 — Remove the always-on materials HUD

Remove the right-side HUD registration, rendering, touch/wheel capture, local inventory polling and server-side periodic progress/material panel broadcasts. Explicit Materials menu and local/server material queries, missing-material checks, placement and completion/automatic unloading remain available. Retain the optional legacy panel packet schema only as a hidden handshake; incoming older panels are ignored. LPV1/LPV2 option bit 4 is ignored without affecting the remaining preferences.
