# CTauri MCP (`ctauri-mcp`)

Standalone `stdio` Model Context Protocol (MCP) server for AI agents working with **CTauri** (Tauri v3 + CEF on macOS ARM64 and Windows).

## Capabilities

- **CEF & CTauri guidance**:
  - `ctauri_guide` (`cef-overview`, `cef-setup`, `cef-macos`, `cef-windows`, `cef-ipc-security`, `cef-protocols`, `cef-bundling`, `cef-mcp-bridge`, `migration-v2`)
  - `ctauri_plugins` (all 11 built-in CTauri plugins, Cargo features, Rust traits, and `@tauri-apps/api/*` bindings)
  - `ctauri_permissions` (`core:<plugin>:*` ACL identifiers and `capabilities/default.json` templates)
- **Environment & bundle diagnostics**:
  - `ctauri_doctor` (checks `rustc`, `cargo-tauri`, `cmake`, `ninja`, `cargo-nextest`, `pnpm`, `plutil`, `codesign`, `xcode-select`, and cached `CEF_PATH`)
  - `ctauri_inspect_bundle` (validates macOS `.app` CEF framework & binary, all 5 helper apps & executables, `plutil -lint`, and `codesign --verify`)
- **Live CEF / CDP bridge proxy**:
  - `ctauri_list_sessions` (discovers running dev apps from `~/.ctauri/mcp/*.json`, pruning dead PIDs and unreachable sockets)
  - Proxies `ctauri_window_state`, `ctauri_dom_snapshot`, `ctauri_eval_js`, `ctauri_screenshot`, `ctauri_console_logs`, `ctauri_network_logs`, `ctauri_click`, `ctauri_type_text`, and `ctauri_press_key` to the running app's loopback `mcp_bridge` endpoint.

## Install

```bash
cargo install --path crates/ctauri-mcp
```

## Agent Configuration

### Antigravity (`~/.gemini/config/mcp_config.json`)

```json
{
  "mcpServers": {
    "ctauri": {
      "command": "ctauri-mcp",
      "args": []
    }
  }
}
```

### Bricks (`<home>/mcp.toml`)

```toml
[servers.ctauri]
command = "ctauri-mcp"
args = []
```

### Claude Code / Cursor (`.mcp.json`)

```json
{
  "mcpServers": {
    "ctauri": {
      "command": "ctauri-mcp",
      "args": []
    }
  }
}
```
