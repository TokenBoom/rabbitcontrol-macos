# Third-Party Notices

This repository incorporates design references and algorithms adapted from the following third-party open-source project(s). All original copyright and license notices are preserved below.

---

## OpenUU

- **Repository**: https://github.com/onekb/OpenUU
- **License**: MIT License
- **Copyright**: `Copyright (c) 2026 onekb`

### Referenced Modules & Capabilities in `rabbitcontrol-macos`

1. **`crates/rc-platform-macos/src/window_mode/`**:
   - Multi-process / Helper application ownership resolution (`NSWorkspace` + `sysctl(KERN_PROC_ALL)` ancestor tracing + `proc_pidpath` `.app/` bundle detection)
   - Accessibility (`AXUIElement`) 4-way window lookup and strict frame matching without fallback to `windows[0]` / `kAXMainWindow`
   - 4-state shared window topology engine (`Normal` / `Minimized` / `Suppressed` / `OffSpace`), safe resize & close flows, and virtual display migration/rescue invariants
   - On-demand live Dock icon background removal (8-corner sampling + 4-neighbor BFS) and Accessibility-based Dock badge / Notification Center banner polling
2. **`crates/rc-capture-macos/src/window_sck/` & `crates/rc-capture-macos/src/ffi/window_*`**:
   - Per-window `ScreenCaptureKit` capture configuration, custom popover alpha ghost-shell filtering, transparent drop-shadow margin cropping (`content_inset`), and static first-frame fallback
3. **`crates/rc-input-macos/src/window_router/` & `crates/rc-audio-macos/src/app_capture/`**:
   - Silent cursor save/restore and popover-aware window input routing, local IME UTF-16 chunked injection, and per-application CoreAudio Process Tap / SCK audio capture fallback
4. **`crates/rc-dock-proxy-macos/`**:
   - Standalone `--dock-proxy` multi-process native AppKit window isolation, bounded `.app` wrapper construction, 5-byte UDS video fast-path framing, composited Dock icon badge layout, resize throttle/aspect-snap guards, popover coordinate clamping, native `NSTextInputClient` IME integration, `NSFilePromiseProvider` streaming drag-out with non-activating HUD, and `UNUserNotificationCenter` click-to-focus routing

### MIT License Text

```text
MIT License

Copyright (c) 2026 onekb

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
