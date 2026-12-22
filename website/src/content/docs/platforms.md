---
title: Platforms and backends
description: Which hosts and renderers novaui has, and how a window looks on each.
---

## Backends

One WGSL shader is the only GPU source; naga translates it to HLSL for D3D11 and to SPIR-V for
Vulkan, so both APIs issue the same draws. The software renderer is the reference every GPU path
is tested against.

| Backend | Platforms | Window | Notes |
|---|---|---|---|
| `d3d11` | Windows | flip-model swap chain, `Present1` dirty rectangles, frame-latency object, `StateCache`, dynamic constant buffer, batched backdrop passes | default on Windows |
| `vk` | Linux | FIFO swap chain, 2 frames in flight, 16 MiB slab sub-allocator, batched barriers, persistent descriptor sets, damage kept per image | default on Linux |
| `sw` | all | GDI (Win32) / double-buffered `wl_shm_pool` (Wayland) / `XPutImage` (X11), persistent `BandPool` | fallback, reference |

## Hosts

| Host | Selected | Input method | Shadow and edge |
|---|---|---|---|
| Win32 | Windows | IMM32: inline composition, the candidate window at the caret | DWM: rounded corners and a 1-px border on Windows 11, a 1-px edge drawn by novaui on Windows 10 |
| Wayland | a Wayland session | `zwp_text_input_v3`: inline composition, candidates at the caret | client-side; KWin's shadow protocol on KDE; pauses drawing when `Suspended` |
| X11 | otherwise, or `NOVAUI_X11=1` | XIM: over-the-spot at the caret, else on-the-spot | `_KDE_NET_WM_SHADOW` on KWin; tracks visibility via `Host::visible()` and cleans up its software GC on drop |

Every window is frameless: the app draws its title bar and answers `App::nc_hit`. A press on the
caption is first an ordinary press to the app (it closes a flyout), then the platform's
title-bar actions follow: drag to move, double-click to maximize, right-click for the window
menu.

Wayland uses fractional scaling when the compositor offers it. On Windows the window's scale
follows the monitor's DPI.

## Environment

| Variable | Effect |
|---|---|
| `NOVAUI_FONTS=<dir>` | where the bundled fonts are (default `fonts/` beside the executable) |
| `NOVAUI_TRACE=<file>` | runtime counters, once a second ([Performance](/performance/)) |
| `NOVAUI_AUDIT=1` | the phase and damage checks in a release build |
| `NOVAUI_TEXT_LOG` | log glyph-atlas start-overs |
| `NOVAUI_X11=1` | force X11 in a Wayland session |

## Not yet

Colour emoji, more than one main window per process (an app can open
[overlays](/components/overlay/) beside it), HDR output on Vulkan, GLES and Metal backends,
multi-line text, sliders, tables.
