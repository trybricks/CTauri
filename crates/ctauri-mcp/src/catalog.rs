// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Built-in CTauri + CEF knowledge base, native plugin catalog, and ACL reference.

use serde::Serialize;

/// A curated documentation topic exposed by `ctauri_guide` and `ctauri://guide/<topic>`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct GuideTopic {
  pub id: &'static str,
  pub title: &'static str,
  pub summary: &'static str,
  pub content: &'static str,
}

/// Metadata for one of the 11 native built-in CTauri plugins.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PluginInfo {
  pub name: &'static str,
  pub cargo_feature: &'static str,
  pub rust_module: &'static str,
  pub extension_trait: &'static str,
  pub plugin_init: &'static str,
  pub key_methods: &'static [&'static str],
  pub js_import: &'static str,
  pub cef_notes: &'static str,
}

/// ACL permission metadata for a built-in CTauri plugin.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PermissionInfo {
  pub plugin: &'static str,
  pub default_identifier: Option<&'static str>,
  pub default_includes: &'static [&'static str],
  pub allow_identifiers: &'static [&'static str],
  pub deny_identifiers: &'static [&'static str],
  pub notes: &'static str,
}

pub const GUIDE_TOPICS: &[GuideTopic] = &[
  GuideTopic {
    id: "cef-overview",
    title: "CTauri + CEF Architecture Overview",
    summary: "Dedicated Tauri v3 + CEF 156.6.0 runtime targeting macOS ARM64 and Windows.",
    content: r#"# CTauri Architecture Overview

CTauri is a dedicated Tauri v3 + Chromium Embedded Framework (CEF) runtime targeting **macOS ARM64** and **Windows**.

## Key Crate & Package Versions
- `tauri` (`3.0.0-alpha.6`), `tauri-build` (`3.0.0-alpha.4`), `tauri-cli` (`3.0.0-alpha.6`), `tauri-bundler` (`3.0.0-alpha.5`)
- `tauri-runtime-cef` (`3.0.0-alpha.7`) pinned to `cef = "=156.6.0"` / `cef-dll-sys = "=156.6.0"`
- `@tauri-apps/api` (`3.0.0-alpha.3`) and `@tauri-apps/cli`

## Compatibility Contract
Internal crate names (`tauri`, `tauri-runtime-cef`, `tauri-build`, `tauri-macros`, `tauri-bundler`), JS package names (`@tauri-apps/api`, `@tauri-apps/cli`), `#[tauri::command]`, `tauri.conf.json`, and `window.__TAURI_INTERNALS__` stay unchanged so existing frontend and Rust command code migrates cleanly.

## Runtime & Plugin Scope
- All runtime stabilization and features target **CEF (`tauri-runtime-cef`)** on **macOS ARM64** and **Windows** (`tauri-runtime-wry` is left untouched).
- All 11 standard plugins (`dialog`, `opener`, `single-instance`, `window-state`, `notification`, `clipboard-manager`, `global-shortcut`, `deep-link`, `autostart`, `keep-awake`, `updater`) live natively inside `crates/tauri/src/` behind Cargo features with automatic `core:<plugin>:*` ACL permissions and `@tauri-apps/api/*` TypeScript bindings (no `plugins-workspace` dependencies).
"#,
  },
  GuideTopic {
    id: "cef-setup",
    title: "CTauri + CEF Project Setup",
    summary: "Entry point macro, Cef::default() runtime wiring, Cargo features, and CEF_PATH caching.",
    content: r#"# CTauri + CEF Project Setup

## 1. `Cargo.toml`
```toml
[dependencies]
tauri = { version = "3.0.0-alpha.6", features = ["dialog", "opener", "updater"] }
tauri-runtime-cef = { version = "3.0.0-alpha.7", features = ["devtools"] }

[build-dependencies]
tauri-build = { version = "3.0.0-alpha.4" }
```
Enabling `devtools` on `tauri-runtime-cef` automatically enables `tauri/devtools` and `tauri-runtime/devtools`, unlocking `WebviewCefExt`, `allocate_devtools_message_id`, and `WebviewMcpBridgeExt::start_mcp_bridge`.

## 2. Entry Point & Runtime Builder
CEF uses a multi-process architecture (browser, renderer, GPU, utility). Mark `main()` with `#[tauri_runtime_cef::cef_entry_point]` so child sub-processes dispatch and exit before browser setup runs:

```rust
#[tauri_runtime_cef::cef_entry_point]
fn main() {
  tauri::Builder::default()
    .runtime(tauri_runtime_cef::Cef::default())
    .run(tauri::generate_context!())
    .expect("error while running CTauri application");
}
```

You can also pass `.browser_runtime_style(RuntimeStyle::Chrome)` on `WebviewWindowBuilder` (the default style this runtime targets).

To block native browser reload shortcuts (`F5`, `Ctrl+F5`, `Ctrl/Cmd+R`, `Ctrl/Cmd+Shift+R`, `Cmd+Opt+R`) and Chromium reload commands (`IDC_RELOAD*`, `IDC_CONTENT_CONTEXT_RELOADFRAME`) in release builds while keeping DevTools popups working:
```rust
.runtime(tauri_runtime_cef::Cef::default().disable_reload_shortcuts(!cfg!(debug_assertions)))
```
Per-window control is also available via `WebviewWindowBuilderCefExt::disable_reload_shortcuts(bool)` / `.reload_hotkeys(bool)` (and `WebviewBuilderCefExt`).

## 3. `CEF_PATH` Distribution Caching & `cargo-tauri` v3 CLI
`tauri-cli` (`3.0.0-alpha.6`) resolves `CEF_PATH` for `cef-dll-sys` builds:
- If `CEF_PATH` is set in the environment, `cargo tauri dev` / `cargo tauri build` passes it through to Cargo and helper builds.
- If `CEF_PATH` is unset, `cargo-tauri` defaults to `<cache_dir>/tauri-cef` (for example `~/Library/Caches/tauri-cef` on macOS or `%LOCALAPPDATA%\tauri-cef` on Windows) so multiple projects share one CEF binary distribution without re-downloading.
- Run `ctauri_doctor` to locate any cached `CEF_PATH` or `target/debug/build/cef-dll-sys/*/out/cef_*` directory on your machine.
"#,
  },
  GuideTopic {
    id: "cef-macos",
    title: "macOS Windowing, Overlay Titlebar, Theme Sync & Obsolete WKWebView Hacks",
    summary: "TitleBarStyle::Overlay, trafficLightPosition, anti-flash startup, NSApplication theme sync, and removing WKWebView casts.",
    content: r#"# CEF on macOS ARM64

## Overlay Titlebar & Drag Regions
- In `tauri.macos.conf.json` (or `WebviewWindowBuilder`): set `"titleBarStyle": "Overlay"`, `"hiddenTitle": true`, and `"trafficLightPosition": { "x": 18, "y": 20 }`.
- Mark draggable areas in HTML/CSS with `data-tauri-drag-region`.
- `tauri-runtime-cef/src/window.rs` automatically re-applies `trafficLightPosition` after appearance changes (`reapply_traffic_light_position_after_appearance_change`).

## Anti-Flash Startup Pattern (`visible: false`)
1. Configure `"visible": false` on the main window in `tauri.conf.json`.
2. In `.setup`, resolve the user's theme and call `window.set_background_color(Some(Color(...)))` to paint the native window/layer before showing.
3. Call `window.show()` once ready. If using `window-state`, CTauri's native module respects `visible: false` at boot and never calls `show()` unexpectedly.

## `NSApplication` Theme Sync on `set_theme`
Calling `window.set_theme(...)` or `app.set_theme(...)` updates both the winit window/CEF request contexts and `NSApplication.appearance` (`NSAppearanceNameDarkAqua` / `NSAppearanceNameAqua` via `platform/macos/application.rs::set_application_theme`), keeping native menus, scrollbars, and AppKit chrome synchronized.

## OS Restart / Shutdown Protection (`applicationShouldTerminate:` & Sudden Termination)
- `AppDelegate::applicationShouldTerminate:` returns `NSTerminateLater` and dispatches `RunEvent::ExitRequested { code: Some(0), api }`, replying `replyToApplicationShouldTerminate(false)` when either `api.prevent_exit()` or `AppCefExt::set_shutdown_block_reason(Some(...))` is active, and `replyToApplicationShouldTerminate(true)` after CEF shutdown otherwise.
- `app.set_shutdown_block_reason(Some("..."))` also balances `NSProcessInfo::processInfo().disableSuddenTermination()` / `enableSuddenTermination()` so macOS never sudden-kills the process without invoking `applicationShouldTerminate:`.

## Why `WKWebView` Hacks (e.g., `webview_menu.rs`) Are Obsolete
Code that calls `window.with_webview(|wv| ...)` and casts `wv.inner()` to `WKWebView` (such as `class_addMethod` for `willOpenMenu:withEvent:` to strip `WKMenuItemIdentifierReload`) **must be removed** under CEF:
- `wv.inner()` is not a `WKWebView` instance on CEF; casting it causes UB/crashes.
- CEF manages its own Chromium context menus and accelerators natively.
"#,
  },
  GuideTopic {
    id: "cef-windows",
    title: "Windows Shutdown, DPI Scaling & Sandbox Notes",
    summary: "WM_ENDSESSION/console control handling, DPI scale_factor conversion, and Windows sandbox status.",
    content: r#"# CEF on Windows

## Shutdown & Console Control Handling (`platform/windows/shutdown.rs`)
- Winit's default window procedure delegates `WM_QUERYENDSESSION`/`WM_ENDSESSION` to `DefWindowProcW` without surfacing an event, and default console control handlers call `ExitProcess` on a control-dispatch thread while Chromium threads are still running.
- CTauri installs dedicated handlers in `crates/tauri-runtime-cef/src/platform/windows/shutdown.rs`:
  - `WM_QUERYENDSESSION`/`WM_ENDSESSION`: when `AppCefExt::set_shutdown_block_reason(Some("..."))` is active, CTauri calls `ShutdownBlockReasonCreate(hwnd, reason)` and returns `FALSE` (`LRESULT(0)`) from `WM_QUERYENDSESSION` (never blocking with a modal dialog) so Windows displays the native restart-blocker UI; when cleared, `ShutdownBlockReasonDestroy` is called. On `WM_ENDSESSION` (`wparam != 0`, including "Restart anyway"), CTauri runs any registered `AppCefExt::on_forced_shutdown` fast flush callback before `TerminateProcess(self, 0)`.
  - `CTRL_C_EVENT` / `CTRL_BREAK_EVENT`: triggers CTauri's graceful main-loop exit so `tauri dev` drains browsers and runs `cef::shutdown` cleanly.
  - `CTRL_CLOSE_EVENT` / `CTRL_LOGOFF_EVENT` / `CTRL_SHUTDOWN_EVENT`: allows a brief grace period for graceful teardown before forcing exit code `0`.

## DPI Scaling
- `crates/tauri-runtime-cef/src/window.rs` converts logical/physical sizes, bounds, and positions using `monitor.scale_factor()` (`to_physical::<i32>` / `to_physical::<u32>`) and serves `WindowMessage::ScaleFactor` / `window.scale_factor()`.

## Windows Chromium Sandbox (`bootstrap.exe` + DLL `RunWinMain`)
- On Windows, Chromium's sandbox requires CEF's `bootstrap.exe` host executable to create `sandbox_info` and invoke `RunWinMain` inside `<ProductName>.dll` (`cdylib`).
- **Opt-in configuration**:
  1. Set `"bundle": { "cef": { "windowsSandbox": true } }` in `tauri.windows.conf.json`.
  2. Export the DLL entry point in `src-tauri/src/lib.rs` with `tauri_runtime_cef::cef_win_dll_entry_point!(run);` (a no-op on non-Windows targets).
  3. Ensure `src-tauri/Cargo.toml` defines `crate-type = ["staticlib", "cdylib", "rlib"]`.
- **Bundling & signing**: `tauri-cli` builds both `--bins` and `--lib`, and `tauri-bundler` stages `<ProductName>.exe` verbatim from CEF's `bootstrap.exe` (skipping `rcedit` to keep its Authenticode/sandbox layout intact), alongside `<ProductName>.dll` and `<ProductName>.exe.manifest`, signing both `.exe` and `.dll`.
- **Fallback**: When `windowsSandbox` is `false` (default) or running a standalone `.exe` without `bootstrap.exe`, `sandbox_info` is null and CTauri automatically enables `CefSettings.no_sandbox` / `--no-sandbox`.
"#,
  },
  GuideTopic {
    id: "cef-ipc-security",
    title: "CEF IPC Origin & Main-Frame Security",
    summary: "is_ipc_origin_allowed, main-frame enforcement, blocking sandboxed iframes, and authoritative browser frame.url().",
    content: r#"# CEF IPC Origin & Main-Frame Security

CTauri enforces strict IPC isolation in `crates/tauri-runtime-cef/src/cef_impl/ipc.rs`.

## Two-Layer Enforcement
1. **Renderer Context Creation (`TauriRenderProcessHandler::on_context_created`)**:
   - Checks `frame.is_main() != 0`.
   - Checks `is_ipc_origin_allowed(&frame.url())`.
   - Only installs `window.ipc.postMessage` if both pass.
2. **Browser Process Verification (`on_process_message_received`)**:
   - Verifies `source_process == ProcessId::RENDERER` and `frame.is_main() != 0`.
   - Always reads the authoritative browser-side `frame.url()` rather than trusting any renderer-supplied origin string.
   - Re-checks `is_ipc_origin_allowed(&url)` before invoking Tauri's IPC handler.

## Origin Policy (`is_ipc_origin_allowed`)
- **Blocked**: sandboxed and opaque origins (`about:srcdoc`, `about:blank`, `data:`, `blob:`, `javascript:`, `file:`, `ftp:`, `ws:`, `wss:`) and external web origins (`https://example.com/`). Sandboxed iframes cannot access `window.ipc.postMessage`.
- **Allowed**: custom app schemes (such as `tauri://localhost/...`) and loopback HTTP/HTTPS (`localhost`, `127.0.0.1`, `[::1]`, `tauri.localhost`, and `*.localhost`).
"#,
  },
  GuideTopic {
    id: "cef-protocols",
    title: "Custom Protocols & HTTP Byte-Range Streaming",
    summary: "UriSchemeHandlerFactory Range (206/416), Accept-Ranges: bytes, and exact response_length.",
    content: r#"# Custom Protocols & Byte-Range Streaming

Custom protocols in CEF are served through `UriSchemeHandlerFactory` (`crates/tauri-runtime-cef/src/cef_impl/request_handler.rs`).

## Byte-Range Support (`Range: bytes=...`)
- `parse_byte_range` handles single inclusive byte ranges (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`).
- Satisfiable ranges return **`206 Partial Content`** with `Content-Range: bytes <start>-<end>/<total>` and `Accept-Ranges: bytes`, enabling seeking in `<video>`, `<audio>`, and PDF/media viewers.
- Out-of-bounds or empty-body range requests return **`416 Range Not Satisfiable`**.

## Exact `response_length` & Headers
In `ResourceHandler::response_headers`:
- `response.set_status(...)`, response headers, and `Cache-Control: no-store` are applied to the CEF `Response`.
- `response_length` is set to the exact buffered body length (`response_data.body().get_ref().len() as i64`) so CEF never stalls waiting for EOF or truncates partial content responses.
"#,
  },
  GuideTopic {
    id: "cef-bundling",
    title: "macOS .app Bundling, Helper Apps, Plist Canonicalization & Validation",
    summary: "5 Helper*.app bundles, Chromium Embedded Framework.framework, plutil -convert xml1, and validate_cef_bundle.",
    content: r#"# macOS CEF `.app` Bundling

Implemented in `crates/tauri-bundler/src/bundle/macos/app.rs` and `cef_helper.rs`.

## Required `.app` Bundle Layout
```text
<Product>.app/
  Contents/
    Info.plist
    MacOS/<main_binary_name>
    Frameworks/
      Chromium Embedded Framework.framework/
      <main_binary_name> Helper.app/
      <main_binary_name> Helper (GPU).app/
      <main_binary_name> Helper (Renderer).app/
      <main_binary_name> Helper (Plugin).app/
      <main_binary_name> Helper (Alerts).app/
```

## `Info.plist` Canonicalization Before `codesign`
`canonicalize_bundle_plists` runs `/usr/bin/plutil -convert xml1` on `Contents/Info.plist` and every `Contents/Frameworks/*.app/Contents/Info.plist` before signing so `codesign` and Chromium never fail with `errSecCSInfoPlistFailed`.

## Strict `validate_cef_bundle`
Before completing `cargo tauri build`, `validate_cef_bundle` explicitly verifies that `Chromium Embedded Framework.framework` and all 5 `<main_binary_name> Helper*.app` bundles exist under `Contents/Frameworks/`. Missing any of them fails the build explicitly rather than exiting 0 with a broken bundle.

Use `ctauri_inspect_bundle` to audit any built `.app` bundle (structure, `plutil -lint`, and `codesign --verify --deep --strict`).
"#,
  },
  GuideTopic {
    id: "cef-mcp-bridge",
    title: "Live Native CDP MCP Bridge & Session Discovery",
    summary: "WebviewMcpBridgeExt::start_mcp_bridge, allocate_devtools_message_id, ~/.ctauri/mcp/*.json, and release security guards.",
    content: r#"# Native CEF CDP MCP Bridge (`mcp_bridge.rs`)

`crates/tauri-runtime-cef/src/mcp_bridge.rs` embeds a lightweight loopback HTTP JSON-RPC 2.0 MCP bridge backed directly by CEF's native DevTools protocol APIs.

## Enabling in Dev
Enable the `devtools` feature on `tauri-runtime-cef`, then start the bridge on a `Webview` or `WebviewWindow` inside `.setup`:

```rust
#[cfg(debug_assertions)]
{
  use tauri_runtime_cef::{McpBridgeConfig, WebviewMcpBridgeExt};
  let handle = window.start_mcp_bridge(McpBridgeConfig::new().enabled(true))?;
  // Keep `handle` alive (for example in `app.manage(handle)`); dropping it shuts down the bridge.
}
```

## DevTools Message IDs
`mcp_bridge.rs` uses `allocate_devtools_message_id()` (`crates/tauri-runtime-cef/src/devtools.rs`) for every CDP request so bridge calls never collide with user `on_dev_tools_protocol` / `send_dev_tools_message` traffic.

## Session Discovery (`~/.ctauri/mcp/*.json`)
Live CTauri apps expose session metadata files in `~/.ctauri/mcp/*.json`:
```json
{
  "pid": 12345,
  "app_name": "my-app",
  "window_label": "main",
  "addr": "127.0.0.1:54321",
  "token": null,
  "started_at_epoch_secs": 1700000000
}
```
`ctauri-mcp` discovers active sessions via `ctauri_list_sessions` (pruning dead PIDs and unreachable sockets) and proxies live tools (`ctauri_window_state`, `ctauri_dom_snapshot`, `ctauri_eval_js`, `ctauri_screenshot`, `ctauri_console_logs`, `ctauri_network_logs`, `ctauri_click`, `ctauri_type_text`, `ctauri_press_key`) over `POST /mcp`.

## Release Security Guards
- Disabled by default (`McpBridgeConfig::default().enabled == false`).
- Binds strictly to `127.0.0.1:<port>` (ephemeral port `0` by default) and rejects non-loopback `Host` headers (`403 Forbidden`).
- Refuses to start in release builds (`!cfg!(debug_assertions)`) unless **both** `allow_in_release: true` and a non-empty `auth_token` (checked via constant-time SHA-256 comparison against `Authorization: Bearer <token>`) are configured.
"#,
  },
  GuideTopic {
    id: "migration-v2",
    title: "Migrating from Tauri v2 + plugins-workspace to CTauri v3 + CEF",
    summary: "Step-by-step checklist for upgrading Cargo, Rust plugins, ACL capabilities, @tauri-apps/api, and macOS/Windows code.",
    content: r#"# Migrating from Tauri v2 to CTauri v3 + CEF

1. **Update `Cargo.toml`**:
   - Set `tauri = "3.0.0-alpha.6"`, `tauri-build = "3.0.0-alpha.4"`, `tauri-runtime-cef = { version = "3.0.0-alpha.7", features = ["devtools"] }`.
   - Remove external `tauri-plugin-*` crates (`tauri-plugin-dialog`, `tauri-plugin-opener`, `tauri-plugin-updater`, etc.) and enable CTauri's built-in features on `tauri`: `features = ["dialog", "opener", "updater", ...]`.
2. **Add CEF Entry Point & Runtime**:
   - Add `#[tauri_runtime_cef::cef_entry_point]` on `fn main()`.
   - Add `.runtime(tauri_runtime_cef::Cef::default())` to `tauri::Builder::default()`.
3. **Update Rust Plugin Imports & Init**:
   - Replace `tauri_plugin_dialog::init()` -> `tauri::dialog::init()` (and `DialogExt` from `tauri::dialog::DialogExt`).
   - Replace `tauri_plugin_opener::init()` -> `tauri::opener::init()` (and `OpenerExt` from `tauri::opener::OpenerExt`).
   - Replace `tauri_plugin_updater::Builder::new().build()` -> `tauri::updater::Builder::new().build()` or `tauri::updater::init()` (and `UpdaterExt` from `tauri::updater::UpdaterExt`).
   - Replace `tauri_plugin_single_instance` with `tauri::single_instance::init(...)` (unified with Chromium `ProcessSingleton` via `RunEvent::Relaunch`).
4. **Migrate `capabilities/*.json` ACL Identifiers**:
   - Native CTauri plugins live under the `core:` namespace (`"dialog:default"` -> `"core:dialog:default"`, `"opener:default"` -> `"core:opener:default"`, `"updater:default"` -> `"core:updater:default"`, etc.). Run `ctauri_permissions` for exact identifiers.
5. **Update Frontend Packages (`package.json`)**:
   - Upgrade `@tauri-apps/api` to `3.0.0-alpha.3` and `@tauri-apps/cli` to v3.
   - Remove `@tauri-apps/plugin-*` packages and import from `@tauri-apps/api/dialog`, `@tauri-apps/api/opener`, `@tauri-apps/api/updater`, etc.
6. **Remove `WKWebView` Hacks**:
   - Delete any `webview.with_webview` code that casts `webview.inner()` to `WKWebView` (such as `webview_menu.rs`).
   - Keep `"visible": false` -> `set_background_color` -> `show()` and `TitleBarStyle::Overlay` + `trafficLightPosition` + `data-tauri-drag-region`.
7. **Verify Environment & Bundle**:
   - Run `ctauri_doctor` to check `cmake`, `ninja`, `cargo-nextest`, `pnpm`, `plutil`, `codesign`, and `CEF_PATH`.
   - After `cargo tauri build`, run `ctauri_inspect_bundle` on the `.app` output.
"#,
  },
];

pub const PLUGINS: &[PluginInfo] = &[
  PluginInfo {
    name: "dialog",
    cargo_feature: "dialog",
    rust_module: "tauri::dialog",
    extension_trait: "tauri::dialog::DialogExt",
    plugin_init: "tauri::dialog::init()",
    key_methods: &[
      "app.dialog().file() -> FileDialogBuilder",
      "app.dialog().message(msg) -> MessageDialogBuilder",
      "FileDialogBuilder::{pick_file, pick_files, pick_folder, pick_folders, save_file, blocking_pick_file, blocking_save_file}",
      "MessageDialogBuilder::{show, blocking_show}",
    ],
    js_import: "@tauri-apps/api/dialog (open, save, message, ask, confirm)",
    cef_notes: "Uses native OS dialogs via rfd without requiring fs plugin permissions.",
  },
  PluginInfo {
    name: "opener",
    cargo_feature: "opener",
    rust_module: "tauri::opener",
    extension_trait: "tauri::opener::OpenerExt",
    plugin_init: "tauri::opener::init()",
    key_methods: &[
      "app.opener().open_url(url, with)",
      "app.opener().open_path(path, with)",
      "app.opener().reveal_item_in_dir(path)",
    ],
    js_import: "@tauri-apps/api/opener (openUrl, openPath, revealItemInDir)",
    cef_notes: "Opens external URLs and files in the OS default browser/handler outside CEF.",
  },
  PluginInfo {
    name: "single-instance",
    cargo_feature: "single-instance",
    rust_module: "tauri::single_instance",
    extension_trait: "tauri::single_instance::SingleInstanceExt",
    plugin_init: "tauri::single_instance::init(|app, args, cwd| { ... })",
    key_methods: &[
      "app.single_instance().on_relaunch(|app, args, cwd| ...)",
      "app.single_instance().notify_relaunch(args, cwd)",
      "RunEvent::Relaunch { args, cwd }",
    ],
    js_import: "Event 'single-instance://relaunch' via @tauri-apps/api/event (no separate JS module)",
    cef_notes: "Unified with Chromium ProcessSingleton on CEF's root cache path via RunEvent::Relaunch; never opens a competing OS lock file or socket.",
  },
  PluginInfo {
    name: "window-state",
    cargo_feature: "window-state",
    rust_module: "tauri::window_state",
    extension_trait: "tauri::window_state::{AppHandleExt, WindowExt}",
    plugin_init: "tauri::window_state::init() / tauri::window_state::Builder::new().build()",
    key_methods: &[
      "app.save_window_state(StateFlags::all())",
      "window.restore_state(StateFlags::all())",
      "Builder::new().with_filename(...).with_state_flags(...).with_denylist(...).build()",
    ],
    js_import: "@tauri-apps/api/windowState (saveWindowState, restoreState, restoreStateCurrent, StateFlags)",
    cef_notes: "Preserves `visible: false` at boot: automatic boot restore never calls `show()` on a window configured hidden, preserving anti-flash startup.",
  },
  PluginInfo {
    name: "notification",
    cargo_feature: "notification",
    rust_module: "tauri::notification",
    extension_trait: "tauri::notification::NotificationExt",
    plugin_init: "tauri::notification::init()",
    key_methods: &[
      "app.notification().builder() -> NotificationBuilder",
      "app.notification().show(data)",
      "app.notification().permission_state()",
      "app.notification().is_permission_granted()",
      "app.notification().request_permission()",
    ],
    js_import: "@tauri-apps/api/notification (isPermissionGranted, requestPermission, sendNotification)",
    cef_notes: "Backed by notify-rust gated strictly to macOS and Windows (no Linux zbus dependency).",
  },
  PluginInfo {
    name: "clipboard-manager",
    cargo_feature: "clipboard-manager",
    rust_module: "tauri::clipboard_manager",
    extension_trait: "tauri::clipboard_manager::ClipboardExt",
    plugin_init: "tauri::clipboard_manager::init()",
    key_methods: &[
      "app.clipboard().read_text()",
      "app.clipboard().write_text(text)",
      "app.clipboard().read_image()",
      "app.clipboard().write_image(&image)",
      "app.clipboard().clear()",
    ],
    js_import: "@tauri-apps/api/clipboard (readText, writeText, readImage, writeImage, clear)",
    cef_notes: "Native arboard clipboard access in Rust; all 5 IPC commands are off by default in ACL and must be explicitly allowed.",
  },
  PluginInfo {
    name: "global-shortcut",
    cargo_feature: "global-shortcut",
    rust_module: "tauri::global_shortcut",
    extension_trait: "tauri::global_shortcut::GlobalShortcutExt",
    plugin_init: "tauri::global_shortcut::init()",
    key_methods: &[
      "app.global_shortcut().register(shortcut)",
      "app.global_shortcut().on_shortcut(shortcut, handler)",
      "app.global_shortcut().unregister(shortcut)",
      "app.global_shortcut().unregister_all()",
      "app.global_shortcut().is_registered(shortcut)",
    ],
    js_import: "@tauri-apps/api/globalShortcut (register, registerAll, unregister, unregisterAll, isRegistered)",
    cef_notes: "Backed by global-hotkey; fires globally even when CEF browser windows are unfocused.",
  },
  PluginInfo {
    name: "deep-link",
    cargo_feature: "deep-link",
    rust_module: "tauri::deep_link",
    extension_trait: "tauri::deep_link::DeepLinkExt",
    plugin_init: "tauri::deep_link::init()",
    key_methods: &[
      "app.deep_link().get_current()",
      "app.deep_link().on_open_url(cb)",
      "app.deep_link().register(scheme)",
      "app.deep_link().is_registered(scheme)",
    ],
    js_import: "@tauri-apps/api/deepLink (getCurrent, register, isRegistered, onOpenUrl)",
    cef_notes: "macOS receives URLs through NSApplicationDelegate::application_openURLs; Windows uses winreg and forwards secondary launches via Chromium ProcessSingleton.",
  },
  PluginInfo {
    name: "autostart",
    cargo_feature: "autostart",
    rust_module: "tauri::autostart",
    extension_trait: "tauri::autostart::AutostartExt",
    plugin_init: "tauri::autostart::init() / tauri::autostart::Builder::new().build()",
    key_methods: &[
      "app.autolaunch().enable()",
      "app.autolaunch().disable()",
      "app.autolaunch().is_enabled()",
    ],
    js_import: "@tauri-apps/api/autostart (enable, disable, isEnabled)",
    cef_notes: "Backed by auto-launch; `core:autostart:default` only grants `is_enabled` (enable/disable require explicit ACL grants).",
  },
  PluginInfo {
    name: "keep-awake",
    cargo_feature: "keep-awake",
    rust_module: "tauri::keep_awake",
    extension_trait: "tauri::keep_awake::KeepAwakeExt",
    plugin_init: "Auto-registered when `keep-awake` feature is enabled on `tauri`",
    key_methods: &[
      "app.keep_awake().set(active: bool) -> Result<()>",
      "app.keep_awake().active() -> bool",
    ],
    js_import: "@tauri-apps/api/keepAwake (setKeepAwake, isKeepAwakeActive)",
    cef_notes: "Prevents system idle sleep with automatic release on Drop/exit. macOS spawns `/usr/bin/caffeinate -i -w <pid>`; Windows runs `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` / `ES_CONTINUOUS` on a dedicated OS thread via `mpsc`.",
  },
  PluginInfo {
    name: "updater",
    cargo_feature: "updater",
    rust_module: "tauri::updater",
    extension_trait: "tauri::updater::UpdaterExt",
    plugin_init: "tauri::updater::init() / tauri::updater::Builder::new().build()",
    key_methods: &[
      "app.updater()",
      "app.updater_builder() -> UpdaterBuilder",
      "Update::{download, install, download_and_install}",
    ],
    js_import: "@tauri-apps/api/updater (check, Update)",
    cef_notes: "Verifies Minisign signatures, validates CEF framework presence in staged macOS `.app` archives, and performs atomic bundle swap with rollback (`swap_app_bundle_with_rollback`).",
  },
];

pub const PERMISSIONS: &[PermissionInfo] = &[
  PermissionInfo {
    plugin: "dialog",
    default_identifier: Some("core:dialog:default"),
    default_includes: &[
      "core:dialog:allow-open",
      "core:dialog:allow-save",
      "core:dialog:allow-message",
      "core:dialog:allow-ask",
      "core:dialog:allow-confirm",
    ],
    allow_identifiers: &[
      "core:dialog:allow-open",
      "core:dialog:allow-save",
      "core:dialog:allow-message",
      "core:dialog:allow-ask",
      "core:dialog:allow-confirm",
    ],
    deny_identifiers: &[
      "core:dialog:deny-open",
      "core:dialog:deny-save",
      "core:dialog:deny-message",
      "core:dialog:deny-ask",
      "core:dialog:deny-confirm",
    ],
    notes: "Default set enables all 5 dialog commands.",
  },
  PermissionInfo {
    plugin: "opener",
    default_identifier: Some("core:opener:default"),
    default_includes: &[
      "core:opener:allow-open-url",
      "core:opener:allow-open-path",
      "core:opener:allow-reveal-item-in-dir",
    ],
    allow_identifiers: &[
      "core:opener:allow-open-url",
      "core:opener:allow-open-path",
      "core:opener:allow-reveal-item-in-dir",
    ],
    deny_identifiers: &[
      "core:opener:deny-open-url",
      "core:opener:deny-open-path",
      "core:opener:deny-reveal-item-in-dir",
    ],
    notes: "Default set enables all 3 opener commands.",
  },
  PermissionInfo {
    plugin: "single-instance",
    default_identifier: None,
    default_includes: &[],
    allow_identifiers: &[],
    deny_identifiers: &[],
    notes: "No IPC commands or `core:single-instance:*` permissions; uses Rust `RunEvent::Relaunch` and emits `single-instance://relaunch` (covered by `core:event:default` / `core:default`).",
  },
  PermissionInfo {
    plugin: "window-state",
    default_identifier: Some("core:window-state:default"),
    default_includes: &[
      "core:window-state:allow-save-window-state",
      "core:window-state:allow-restore-state",
      "core:window-state:allow-restore-state-current",
    ],
    allow_identifiers: &[
      "core:window-state:allow-save-window-state",
      "core:window-state:allow-restore-state",
      "core:window-state:allow-restore-state-current",
    ],
    deny_identifiers: &[
      "core:window-state:deny-save-window-state",
      "core:window-state:deny-restore-state",
      "core:window-state:deny-restore-state-current",
    ],
    notes: "Default set enables all 3 window-state commands.",
  },
  PermissionInfo {
    plugin: "notification",
    default_identifier: Some("core:notification:default"),
    default_includes: &[
      "core:notification:allow-notify",
      "core:notification:allow-is-permission-granted",
      "core:notification:allow-request-permission",
    ],
    allow_identifiers: &[
      "core:notification:allow-notify",
      "core:notification:allow-is-permission-granted",
      "core:notification:allow-request-permission",
    ],
    deny_identifiers: &[
      "core:notification:deny-notify",
      "core:notification:deny-is-permission-granted",
      "core:notification:deny-request-permission",
    ],
    notes: "Default set enables all 3 notification commands.",
  },
  PermissionInfo {
    plugin: "clipboard-manager",
    default_identifier: Some("core:clipboard-manager:default"),
    default_includes: &[],
    allow_identifiers: &[
      "core:clipboard-manager:allow-read-text",
      "core:clipboard-manager:allow-write-text",
      "core:clipboard-manager:allow-read-image",
      "core:clipboard-manager:allow-write-image",
      "core:clipboard-manager:allow-clear",
    ],
    deny_identifiers: &[
      "core:clipboard-manager:deny-read-text",
      "core:clipboard-manager:deny-write-text",
      "core:clipboard-manager:deny-read-image",
      "core:clipboard-manager:deny-write-image",
      "core:clipboard-manager:deny-clear",
    ],
    notes: "`core:clipboard-manager:default` enables NO commands by default; explicitly add `core:clipboard-manager:allow-*` as needed.",
  },
  PermissionInfo {
    plugin: "global-shortcut",
    default_identifier: Some("core:global-shortcut:default"),
    default_includes: &[
      "core:global-shortcut:allow-register",
      "core:global-shortcut:allow-unregister",
      "core:global-shortcut:allow-unregister-all",
      "core:global-shortcut:allow-is-registered",
    ],
    allow_identifiers: &[
      "core:global-shortcut:allow-register",
      "core:global-shortcut:allow-unregister",
      "core:global-shortcut:allow-unregister-all",
      "core:global-shortcut:allow-is-registered",
    ],
    deny_identifiers: &[
      "core:global-shortcut:deny-register",
      "core:global-shortcut:deny-unregister",
      "core:global-shortcut:deny-unregister-all",
      "core:global-shortcut:deny-is-registered",
    ],
    notes: "Default set enables all 4 global-shortcut commands.",
  },
  PermissionInfo {
    plugin: "deep-link",
    default_identifier: Some("core:deep-link:default"),
    default_includes: &[
      "core:deep-link:allow-get-current",
      "core:deep-link:allow-register",
      "core:deep-link:allow-is-registered",
    ],
    allow_identifiers: &[
      "core:deep-link:allow-get-current",
      "core:deep-link:allow-register",
      "core:deep-link:allow-is-registered",
    ],
    deny_identifiers: &[
      "core:deep-link:deny-get-current",
      "core:deep-link:deny-register",
      "core:deep-link:deny-is-registered",
    ],
    notes: "Default set enables all 3 deep-link commands.",
  },
  PermissionInfo {
    plugin: "autostart",
    default_identifier: Some("core:autostart:default"),
    default_includes: &["core:autostart:allow-is-enabled"],
    allow_identifiers: &[
      "core:autostart:allow-enable",
      "core:autostart:allow-disable",
      "core:autostart:allow-is-enabled",
    ],
    deny_identifiers: &[
      "core:autostart:deny-enable",
      "core:autostart:deny-disable",
      "core:autostart:deny-is-enabled",
    ],
    notes: "`core:autostart:default` only includes `allow-is-enabled`; add `core:autostart:allow-enable` / `allow-disable` if frontend toggling is needed.",
  },
  PermissionInfo {
    plugin: "keep-awake",
    default_identifier: Some("core:keep-awake:default"),
    default_includes: &[
      "core:keep-awake:allow-set",
      "core:keep-awake:allow-active",
    ],
    allow_identifiers: &[
      "core:keep-awake:allow-set",
      "core:keep-awake:allow-active",
    ],
    deny_identifiers: &[
      "core:keep-awake:deny-set",
      "core:keep-awake:deny-active",
    ],
    notes: "Default set enables both `set` and `active` commands.",
  },
  PermissionInfo {
    plugin: "updater",
    default_identifier: Some("core:updater:default"),
    default_includes: &[
      "core:updater:allow-check",
      "core:updater:allow-download",
      "core:updater:allow-install",
      "core:updater:allow-download-and-install",
    ],
    allow_identifiers: &[
      "core:updater:allow-check",
      "core:updater:allow-download",
      "core:updater:allow-install",
      "core:updater:allow-download-and-install",
    ],
    deny_identifiers: &[
      "core:updater:deny-check",
      "core:updater:deny-download",
      "core:updater:deny-install",
      "core:updater:deny-download-and-install",
    ],
    notes: "Default set enables all 4 updater commands.",
  },
];

/// Looks up a guide topic by exact ID.
pub fn find_guide(topic: &str) -> Option<&'static GuideTopic> {
  GUIDE_TOPICS.iter().find(|entry| entry.id == topic)
}

/// Returns all matching plugins, or all 11 plugins when `plugin` is `None`.
pub fn query_plugins(plugin: Option<&str>) -> Result<Vec<&'static PluginInfo>, String> {
  match plugin {
    Some(name) => {
      let normalized = name.trim().to_ascii_lowercase();
      if let Some(found) = PLUGINS.iter().find(|p| p.name == normalized) {
        Ok(vec![found])
      } else {
        let valid: Vec<&str> = PLUGINS.iter().map(|p| p.name).collect();
        Err(format!(
          "Unknown native plugin '{name}'. Available plugins: {}",
          valid.join(", ")
        ))
      }
    }
    None => Ok(PLUGINS.iter().collect()),
  }
}

/// Returns matching permission records and a ready-to-use `capabilities/default.json` snippet.
pub fn query_permissions(
  plugin: Option<&str>,
) -> Result<(Vec<&'static PermissionInfo>, serde_json::Value), String> {
  let records: Vec<&'static PermissionInfo> = match plugin {
    Some(name) => {
      let normalized = name.trim().to_ascii_lowercase();
      if let Some(found) = PERMISSIONS.iter().find(|p| p.plugin == normalized) {
        vec![found]
      } else {
        let valid: Vec<&str> = PERMISSIONS.iter().map(|p| p.plugin).collect();
        return Err(format!(
          "Unknown native plugin '{name}'. Available plugins: {}",
          valid.join(", ")
        ));
      }
    }
    None => PERMISSIONS.iter().collect(),
  };

  let mut perms = vec![
    "core:default".to_string(),
    "core:window:allow-start-dragging".to_string(),
    "core:window:allow-show".to_string(),
  ];

  for rec in &records {
    if rec.plugin == "clipboard-manager" {
      perms.push("core:clipboard-manager:allow-read-text".to_string());
      perms.push("core:clipboard-manager:allow-write-text".to_string());
    } else if rec.plugin == "autostart" {
      perms.push("core:autostart:default".to_string());
      perms.push("core:autostart:allow-enable".to_string());
      perms.push("core:autostart:allow-disable".to_string());
    } else if let Some(default_id) = rec.default_identifier {
      perms.push(default_id.to_string());
    }
  }

  let snippet = serde_json::json!({
    "$schema": "../gen/schemas/desktop-schema.json",
    "identifier": "default",
    "description": "Capability for the main window",
    "windows": ["main"],
    "permissions": perms
  });

  Ok((records, snippet))
}

/// Formats all 11 plugins as readable Markdown for MCP resource reads.
pub fn format_plugins_markdown() -> String {
  let mut out = String::from("# CTauri Native Built-In Plugins\n\n");
  for p in PLUGINS {
    out.push_str(&format!(
      "## `{}` (feature `{}`)\n- Rust module: `{}`\n- Extension trait: `{}`\n- Init: `{}`\n- JS import: `{}`\n- CEF notes: {}\n- Key methods:\n",
      p.name, p.cargo_feature, p.rust_module, p.extension_trait, p.plugin_init, p.js_import, p.cef_notes
    ));
    for m in p.key_methods {
      out.push_str(&format!("  - `{m}`\n"));
    }
    out.push('\n');
  }
  out
}

/// Formats all ACL permissions and a sample `capabilities/default.json` as Markdown.
pub fn format_permissions_markdown() -> String {
  let (_, snippet) = query_permissions(None).expect("all permissions query cannot fail");
  let mut out = String::from("# CTauri Native Plugin ACL Permissions\n\n");
  for perm in PERMISSIONS {
    out.push_str(&format!("## `{}`\n", perm.plugin));
    if let Some(def) = perm.default_identifier {
      out.push_str(&format!("- Default identifier: `{def}`\n"));
    } else {
      out.push_str("- Default identifier: none\n");
    }
    if !perm.default_includes.is_empty() {
      out.push_str(&format!(
        "- Default includes: {}\n",
        perm
          .default_includes
          .iter()
          .map(|id| format!("`{id}`"))
          .collect::<Vec<_>>()
          .join(", ")
      ));
    }
    if !perm.allow_identifiers.is_empty() {
      out.push_str(&format!(
        "- Allow identifiers: {}\n",
        perm
          .allow_identifiers
          .iter()
          .map(|id| format!("`{id}`"))
          .collect::<Vec<_>>()
          .join(", ")
      ));
    }
    if !perm.deny_identifiers.is_empty() {
      out.push_str(&format!(
        "- Deny identifiers: {}\n",
        perm
          .deny_identifiers
          .iter()
          .map(|id| format!("`{id}`"))
          .collect::<Vec<_>>()
          .join(", ")
      ));
    }
    out.push_str(&format!("- Notes: {}\n\n", perm.notes));
  }
  out.push_str("## Sample `capabilities/default.json`\n```json\n");
  out.push_str(&serde_json::to_string_pretty(&snippet).unwrap_or_default());
  out.push_str("\n```\n");
  out
}
