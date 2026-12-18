// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Session discovery (`~/.ctauri/mcp/*.json`) and HTTP JSON-RPC 2.0 proxy client
//! for live `tauri-runtime-cef::mcp_bridge` instances.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const HTTP_TIMEOUT: Duration = Duration::from_secs(35);
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);

/// Session metadata written by a live CTauri app in `~/.ctauri/mcp/*.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionFile {
  pub pid: u32,
  pub app_name: String,
  pub window_label: String,
  pub addr: String,
  #[serde(default)]
  pub token: Option<String>,
  pub started_at_epoch_secs: u64,
}

/// Discovered live session returned by `list_sessions`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiscoveredSession {
  pub file_path: String,
  pub pid: u32,
  pub app_name: String,
  pub window_label: String,
  pub addr: String,
  pub has_token: bool,
  pub started_at_epoch_secs: u64,
}

#[derive(Debug, Clone)]
struct LoadedSession {
  file_path: PathBuf,
  data: SessionFile,
}

/// Returns the default session discovery directory (`~/.ctauri/mcp`).
pub fn mcp_sessions_dir() -> Option<PathBuf> {
  dirs::home_dir().map(|home| home.join(".ctauri").join("mcp"))
}

/// Checks whether a process ID is currently alive on the host OS.
pub fn is_pid_alive(pid: u32) -> bool {
  if pid == 0 {
    return false;
  }

  #[cfg(unix)]
  {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
      return false;
    };
    // SAFETY: `kill(pid, 0)` does not send a signal; it checks process existence/permissions.
    let rc = unsafe { libc::kill(raw_pid, 0) };
    if rc == 0 {
      return true;
    }
    matches!(
      std::io::Error::last_os_error().raw_os_error(),
      Some(libc::EPERM)
    )
  }

  #[cfg(windows)]
  {
    let filter = format!("PID eq {pid}");
    let Ok(output) = std::process::Command::new("tasklist")
      .args(["/FI", &filter, "/NH", "/FO", "CSV"])
      .output()
    else {
      return true;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.contains(&format!("\"{pid}\""))
  }

  #[cfg(not(any(unix, windows)))]
  {
    true
  }
}

/// Checks whether the bridge loopback socket is accepting connections.
pub(crate) fn is_session_reachable(addr_str: &str) -> bool {
  let Ok(addr) = addr_str.parse::<SocketAddr>() else {
    return false;
  };
  TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
}

/// Lists all live MCP bridge sessions in `~/.ctauri/mcp/`, pruning stale files whose PID exited.
pub fn list_sessions() -> Result<Vec<DiscoveredSession>, String> {
  let Some(dir) = mcp_sessions_dir() else {
    return Err("Could not determine home directory for ~/.ctauri/mcp".to_string());
  };
  list_sessions_in_dir(&dir)
}

pub(crate) fn list_sessions_in_dir(dir: &Path) -> Result<Vec<DiscoveredSession>, String> {
  let loaded = load_and_prune_sessions(dir)?;
  Ok(
    loaded
      .into_iter()
      .map(|entry| DiscoveredSession {
        file_path: entry.file_path.display().to_string(),
        pid: entry.data.pid,
        app_name: entry.data.app_name,
        window_label: entry.data.window_label,
        addr: entry.data.addr,
        has_token: entry
          .data
          .token
          .as_deref()
          .is_some_and(|t| !t.trim().is_empty()),
        started_at_epoch_secs: entry.data.started_at_epoch_secs,
      })
      .collect(),
  )
}

fn load_and_prune_sessions(dir: &Path) -> Result<Vec<LoadedSession>, String> {
  if !dir.exists() {
    return Ok(Vec::new());
  }

  let entries = fs::read_dir(dir)
    .map_err(|err| format!("Failed to read {}: {err}", dir.display()))?;

  let mut live = Vec::new();
  for entry in entries.flatten() {
    let path = entry.path();
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
      continue;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
      continue;
    };
    let Ok(session) = serde_json::from_str::<SessionFile>(&raw) else {
      continue;
    };
    if !is_pid_alive(session.pid) || !is_session_reachable(&session.addr) {
      let _ = fs::remove_file(&path);
      continue;
    }
    live.push(LoadedSession {
      file_path: path,
      data: session,
    });
  }

  live.sort_by(|a, b| {
    b.data
      .started_at_epoch_secs
      .cmp(&a.data.started_at_epoch_secs)
      .then_with(|| a.data.pid.cmp(&b.data.pid))
      .then_with(|| a.data.window_label.cmp(&b.data.window_label))
  });

  Ok(live)
}

/// Proxies a `tools/call` request to a live `mcp_bridge.rs` session discovered in `~/.ctauri/mcp/`.
pub fn call_cdp_tool(
  pid_or_window: Option<&str>,
  cdp_tool_name: &str,
  arguments: Value,
) -> Result<Value, String> {
  let Some(dir) = mcp_sessions_dir() else {
    return Err("Could not determine home directory for ~/.ctauri/mcp".to_string());
  };
  call_cdp_tool_in_dir(&dir, pid_or_window, cdp_tool_name, arguments)
}

pub(crate) fn call_cdp_tool_in_dir(
  dir: &Path,
  pid_or_window: Option<&str>,
  cdp_tool_name: &str,
  arguments: Value,
) -> Result<Value, String> {
  let sessions = load_and_prune_sessions(dir)?;
  let selected = select_session(&sessions, pid_or_window)?;
  send_mcp_tool_call(&selected.data, cdp_tool_name, arguments)
}

fn select_session<'a>(
  sessions: &'a [LoadedSession],
  pid_or_window: Option<&str>,
) -> Result<&'a LoadedSession, String> {
  if sessions.is_empty() {
    return Err(
      "No live CTauri MCP bridge sessions found in ~/.ctauri/mcp/. Start WebviewMcpBridgeExt::start_mcp_bridge in your running app first."
        .to_string(),
    );
  }

  match pid_or_window.map(str::trim).filter(|s| !s.is_empty()) {
    None => {
      if sessions.len() == 1 {
        Ok(&sessions[0])
      } else {
        Err(format!(
          "Multiple live CTauri MCP sessions found ({}). Specify 'session' as PID, window_label, or '<pid>:<window_label>'.",
          format_session_choices(sessions.iter())
        ))
      }
    }
    Some(selector) => {
      let matches: Vec<&LoadedSession> = sessions
        .iter()
        .filter(|s| {
          s.data.pid.to_string() == selector
            || s.data.window_label == selector
            || s.data.app_name == selector
            || format!("{}:{}", s.data.pid, s.data.window_label) == selector
        })
        .collect();

      match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(format!(
          "No live CTauri MCP session matches '{selector}'. Active sessions: {}",
          format_session_choices(sessions.iter())
        )),
        _ => Err(format!(
          "Ambiguous session selector '{selector}'; multiple sessions match ({}). Use PID or '<pid>:<window_label>'.",
          format_session_choices(matches.into_iter())
        )),
      }
    }
  }
}

fn format_session_choices<'a>(sessions: impl Iterator<Item = &'a LoadedSession>) -> String {
  sessions
    .map(|s| {
      format!(
        "{}:{} (app={}, addr={})",
        s.data.pid, s.data.window_label, s.data.app_name, s.data.addr
      )
    })
    .collect::<Vec<_>>()
    .join(", ")
}

fn send_mcp_tool_call(
  session: &SessionFile,
  cdp_tool_name: &str,
  arguments: Value,
) -> Result<Value, String> {
  let addr: SocketAddr = session
    .addr
    .parse()
    .map_err(|err| format!("Invalid session address '{}': {err}", session.addr))?;

  let mut stream = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT)
    .map_err(|err| format!("Failed to connect to MCP bridge at {addr}: {err}"))?;
  let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
  let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));

  let payload = json!({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {
      "name": cdp_tool_name,
      "arguments": arguments,
    }
  });
  let body = serde_json::to_vec(&payload)
    .map_err(|err| format!("Failed to serialize JSON-RPC request: {err}"))?;

  let mut request = format!(
    "POST /mcp HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
    session.addr,
    body.len()
  );
  if let Some(token) = session.token.as_deref().filter(|t| !t.trim().is_empty()) {
    request.push_str(&format!("Authorization: Bearer {}\r\n", token.trim()));
  }
  request.push_str("\r\n");

  stream
    .write_all(request.as_bytes())
    .and_then(|_| stream.write_all(&body))
    .and_then(|_| stream.flush())
    .map_err(|err| format!("Failed to send request to MCP bridge at {addr}: {err}"))?;

  let (status, response_body) = read_http_response(&mut stream)?;
  if status != 200 {
    let text = String::from_utf8_lossy(&response_body);
    return Err(format!(
      "MCP bridge at {addr} returned HTTP {status}: {}",
      text.trim()
    ));
  }

  let rpc_resp: Value = serde_json::from_slice(&response_body)
    .map_err(|err| format!("Invalid JSON-RPC response from {addr}: {err}"))?;

  if let Some(err_obj) = rpc_resp.get("error") {
    let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-32000);
    let msg = err_obj
      .get("message")
      .and_then(Value::as_str)
      .unwrap_or("unknown JSON-RPC error");
    return Err(format!("MCP bridge error ({code}): {msg}"));
  }

  rpc_resp
    .get("result")
    .cloned()
    .ok_or_else(|| "MCP bridge JSON-RPC response missing 'result'".to_string())
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), String> {
  let mut reader = BufReader::new(stream);
  let mut status_line = String::new();
  let n = reader
    .read_line(&mut status_line)
    .map_err(|err| format!("Failed to read HTTP status line: {err}"))?;
  if n == 0 {
    return Err("Empty HTTP response from MCP bridge".to_string());
  }

  let mut parts = status_line.trim_end_matches(['\r', '\n']).split_whitespace();
  let _version = parts.next();
  let status_str = parts
    .next()
    .ok_or_else(|| format!("Malformed HTTP status line: {}", status_line.trim()))?;
  let status: u16 = status_str
    .parse()
    .map_err(|err| format!("Invalid HTTP status code '{status_str}': {err}"))?;

  let mut headers = HashMap::new();
  loop {
    let mut line = String::new();
    let read = reader
      .read_line(&mut line)
      .map_err(|err| format!("Failed to read HTTP headers: {err}"))?;
    if read == 0 {
      break;
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
      break;
    }
    if let Some((name, value)) = trimmed.split_once(':') {
      headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
  }

  let is_chunked = headers
    .get("transfer-encoding")
    .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

  let body = if is_chunked {
    read_chunked_body(&mut reader)?
  } else if let Some(len_str) = headers.get("content-length") {
    let len: usize = len_str
      .parse()
      .map_err(|err| format!("Invalid Content-Length '{len_str}': {err}"))?;
    let mut buf = vec![0u8; len];
    reader
      .read_exact(&mut buf)
      .map_err(|err| format!("Failed to read HTTP response body: {err}"))?;
    buf
  } else {
    let mut buf = Vec::new();
    reader
      .read_to_end(&mut buf)
      .map_err(|err| format!("Failed to read HTTP response body: {err}"))?;
    buf
  };

  Ok((status, body))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, String> {
  let mut body = Vec::new();
  loop {
    let mut size_line = String::new();
    let n = reader
      .read_line(&mut size_line)
      .map_err(|err| format!("Failed to read chunk size: {err}"))?;
    if n == 0 {
      break;
    }
    let hex_len = size_line
      .trim_end_matches(['\r', '\n'])
      .split(';')
      .next()
      .unwrap_or("")
      .trim();
    let chunk_len = usize::from_str_radix(hex_len, 16)
      .map_err(|err| format!("Invalid chunk length '{hex_len}': {err}"))?;
    if chunk_len == 0 {
      break;
    }
    let start = body.len();
    body.resize(start + chunk_len, 0);
    reader
      .read_exact(&mut body[start..])
      .map_err(|err| format!("Failed to read chunk data: {err}"))?;
    let mut crlf = [0u8; 2];
    reader
      .read_exact(&mut crlf)
      .map_err(|err| format!("Failed to read chunk terminator: {err}"))?;
  }
  Ok(body)
}
