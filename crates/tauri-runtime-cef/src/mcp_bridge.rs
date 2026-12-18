// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Native Chrome DevTools Protocol (CDP) MCP bridge for CEF webviews.
//!
//! Exposes a lightweight, loopback-only (`127.0.0.1`) HTTP JSON-RPC 2.0 server
//! implementing the Model Context Protocol (`initialize`, `tools/list`,
//! `tools/call`) backed directly by CEF's native DevTools protocol APIs.
//!
//! Security defaults:
//! - Disabled by default (`McpBridgeConfig::default().enabled == false`).
//! - Binds strictly to `127.0.0.1:<port>` (ephemeral port `0` by default).
//! - Refuses to start in release builds (`!cfg!(debug_assertions)`) unless both
//!   `allow_in_release: true` and a non-empty bearer `auth_token` are provided.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tauri::{Manager, Runtime, Webview, WebviewWindow};

use crate::devtools::{DevToolsMessageIdExhausted, allocate_devtools_message_id};
use crate::tauri_ext::{AsCefWebviewDispatcher, WebviewCefExt};
use crate::webview::DevToolsProtocol;

const DEFAULT_MAX_LOG_ENTRIES: usize = 500;
const DEFAULT_CDP_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_DOM_MAX_CHARS: usize = 32 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const HTTP_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Configuration for the native CDP MCP bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpBridgeConfig {
  /// Explicit opt-in flag. Defaults to `false` in all builds.
  pub enabled: bool,
  /// Explicit opt-in required to run the bridge in release builds.
  pub allow_in_release: bool,
  /// Optional bearer token verified against `Authorization: Bearer <token>`.
  /// Required and must be non-empty in release builds.
  pub auth_token: Option<String>,
  /// Port on `127.0.0.1` to bind. Defaults to `0` (ephemeral OS-assigned port).
  pub port: u16,
  /// Maximum number of console log entries retained in the ring buffer.
  pub max_console_logs: usize,
  /// Maximum number of network log entries retained in the ring buffer.
  pub max_network_logs: usize,
  /// Timeout for individual CDP method calls.
  pub cdp_timeout: Duration,
}

impl Default for McpBridgeConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      allow_in_release: false,
      auth_token: None,
      port: 0,
      max_console_logs: DEFAULT_MAX_LOG_ENTRIES,
      max_network_logs: DEFAULT_MAX_LOG_ENTRIES,
      cdp_timeout: DEFAULT_CDP_TIMEOUT,
    }
  }
}

impl McpBridgeConfig {
  /// Creates a new configuration with secure defaults (disabled, ephemeral port).
  pub fn new() -> Self {
    Self::default()
  }

  /// Enables or disables the MCP bridge.
  #[must_use]
  pub fn enabled(mut self, enabled: bool) -> Self {
    self.enabled = enabled;
    self
  }

  /// Controls whether the bridge is allowed to start in release builds.
  #[must_use]
  pub fn allow_in_release(mut self, allow: bool) -> Self {
    self.allow_in_release = allow;
    self
  }

  /// Sets the bearer authentication token required on `POST /mcp`.
  #[must_use]
  pub fn auth_token(mut self, token: impl Into<String>) -> Self {
    self.auth_token = Some(token.into());
    self
  }

  /// Sets the loopback port to bind on `127.0.0.1` (`0` for an ephemeral port).
  #[must_use]
  pub fn port(mut self, port: u16) -> Self {
    self.port = port;
    self
  }

  /// Sets the maximum number of console entries kept in memory.
  #[must_use]
  pub fn max_console_logs(mut self, max: usize) -> Self {
    self.max_console_logs = max;
    self
  }

  /// Sets the maximum number of network entries kept in memory.
  #[must_use]
  pub fn max_network_logs(mut self, max: usize) -> Self {
    self.max_network_logs = max;
    self
  }

  /// Sets the timeout applied when awaiting a CDP method result.
  #[must_use]
  pub fn cdp_timeout(mut self, timeout: Duration) -> Self {
    self.cdp_timeout = timeout;
    self
  }

  /// Validates this configuration for the current build profile.
  pub fn validate(&self) -> Result<(), McpBridgeError> {
    self.validate_for_build(cfg!(debug_assertions))
  }

  pub(crate) fn validate_for_build(&self, is_debug: bool) -> Result<(), McpBridgeError> {
    if !self.enabled {
      return Err(McpBridgeError::Disabled);
    }

    if let Some(token) = &self.auth_token
      && token.trim().is_empty()
    {
      return Err(McpBridgeError::EmptyAuthToken);
    }

    if !is_debug {
      if !self.allow_in_release {
        return Err(McpBridgeError::ReleaseModeNotAllowed);
      }
      let has_non_empty_token = self
        .auth_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty());
      if !has_non_empty_token {
        return Err(McpBridgeError::ReleaseModeRequiresAuthToken);
      }
    }

    Ok(())
  }
}

/// Errors returned by [`start_mcp_bridge`] and [`WebviewMcpBridgeExt::start_mcp_bridge`].
#[derive(Debug)]
pub enum McpBridgeError {
  /// `McpBridgeConfig::enabled` is `false`.
  Disabled,
  /// `McpBridgeConfig::auth_token` was provided as an empty or whitespace-only string.
  EmptyAuthToken,
  /// Release builds refuse to start the bridge unless `allow_in_release` is `true`.
  ReleaseModeNotAllowed,
  /// Release builds require a non-empty `auth_token`.
  ReleaseModeRequiresAuthToken,
  /// Failed to bind the loopback TCP listener.
  BindFailed(std::io::Error),
  /// Underlying Tauri or CEF runtime error.
  Tauri(tauri::Error),
  /// Native DevTools request identifier space is exhausted.
  DevToolsIdExhausted(DevToolsMessageIdExhausted),
  /// A CDP request timed out before CEF delivered a matching `MethodResult`.
  CdpTimeout { method: String },
  /// The CDP agent returned an error or failed to execute the method.
  CdpProtocol { method: String, message: String },
  /// The CDP agent returned an unexpected payload shape.
  InvalidResponse(String),
}

impl std::fmt::Display for McpBridgeError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Disabled => f.write_str("MCP bridge is disabled in configuration"),
      Self::EmptyAuthToken => f.write_str("MCP bridge auth_token must not be empty"),
      Self::ReleaseModeNotAllowed => {
        f.write_str("MCP bridge is disabled in release builds unless allow_in_release is true")
      }
      Self::ReleaseModeRequiresAuthToken => {
        f.write_str("MCP bridge requires a non-empty auth_token in release builds")
      }
      Self::BindFailed(err) => write!(f, "failed to bind MCP bridge loopback listener: {err}"),
      Self::Tauri(err) => write!(f, "Tauri/CEF runtime error: {err}"),
      Self::DevToolsIdExhausted(err) => write!(f, "{err}"),
      Self::CdpTimeout { method } => write!(f, "timed out waiting for CDP method {method}"),
      Self::CdpProtocol { method, message } => {
        write!(f, "CDP method {method} failed: {message}")
      }
      Self::InvalidResponse(msg) => write!(f, "invalid CDP response: {msg}"),
    }
  }
}

impl std::error::Error for McpBridgeError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      Self::BindFailed(err) => Some(err),
      Self::Tauri(err) => Some(err),
      Self::DevToolsIdExhausted(err) => Some(err),
      _ => None,
    }
  }
}

impl From<tauri::Error> for McpBridgeError {
  fn from(err: tauri::Error) -> Self {
    Self::Tauri(err)
  }
}

impl From<DevToolsMessageIdExhausted> for McpBridgeError {
  fn from(err: DevToolsMessageIdExhausted) -> Self {
    Self::DevToolsIdExhausted(err)
  }
}

/// Handle to a running native CDP MCP bridge HTTP server.
///
/// Dropping the handle signals the server to shut down and joins its accept loop.
pub struct McpBridgeHandle {
  addr: SocketAddr,
  auth_token: Option<String>,
  shutdown: Arc<AtomicBool>,
  thread: Option<JoinHandle<()>>,
  session_file: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for McpBridgeHandle {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("McpBridgeHandle")
      .field("addr", &self.addr)
      .field("auth_token_configured", &self.auth_token.is_some())
      .field("running", &self.is_running())
      .finish()
  }
}

impl McpBridgeHandle {
  /// Returns the bound `127.0.0.1:<port>` socket address.
  pub fn addr(&self) -> SocketAddr {
    self.addr
  }

  /// Returns the bound port on `127.0.0.1`.
  pub fn port(&self) -> u16 {
    self.addr.port()
  }

  /// Returns the full HTTP endpoint URL (`http://127.0.0.1:<port>/mcp`).
  pub fn endpoint_url(&self) -> String {
    format!("http://{}/mcp", self.addr)
  }

  /// Returns the configured bearer token, if any.
  pub fn auth_token(&self) -> Option<&str> {
    self.auth_token.as_deref()
  }

  /// Returns `true` if shutdown has not yet been requested.
  pub fn is_running(&self) -> bool {
    !self.shutdown.load(Ordering::Acquire)
  }

  /// Signals the HTTP server to stop accepting new connections and wakes the accept loop.
  pub fn shutdown(&self) {
    if !self.shutdown.swap(true, Ordering::SeqCst) {
      let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
    }
  }
}

impl Drop for McpBridgeHandle {
  fn drop(&mut self) {
    self.shutdown();
    if let Some(path) = self.session_file.take() {
      let _ = std::fs::remove_file(path);
    }
    if let Some(handle) = self.thread.take()
      && handle.thread().id() != std::thread::current().id()
    {
      let _ = handle.join();
    }
  }
}

/// Captured console entry from `Runtime.consoleAPICalled` or `Log.entryAdded`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsoleLogEntry {
  /// Origin event domain (`"console"` for `Runtime.consoleAPICalled`, or log source).
  pub source: String,
  /// Severity/level (e.g. `"log"`, `"info"`, `"warning"`, `"error"`, `"debug"`).
  pub level: String,
  /// Formatted message text.
  pub text: String,
  /// CDP timestamp when reported by the browser.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timestamp: Option<f64>,
  /// Source URL if available.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  /// 1-based or 0-based line number reported by CDP.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub line_number: Option<u64>,
}

/// Captured network entry from `Network.requestWillBeSent`, `Network.responseReceived`, or `Network.loadingFailed`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetworkLogEntry {
  /// `"request"`, `"response"`, or `"failed"`.
  pub kind: String,
  /// CDP request identifier.
  pub request_id: String,
  /// Request or response URL.
  pub url: String,
  /// HTTP method when available (requests, and correlated responses/failures).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub method: Option<String>,
  /// Resource type reported by CDP (e.g. `"Document"`, `"XHR"`, `"Fetch"`).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub resource_type: Option<String>,
  /// HTTP status code when available (responses).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub status: Option<u64>,
  /// HTTP status text when available (responses).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub status_text: Option<String>,
  /// MIME type when available (responses).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub mime_type: Option<String>,
  /// Error description when available (`Network.loadingFailed`).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error_text: Option<String>,
  /// CDP timestamp when reported.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timestamp: Option<f64>,
}

#[derive(Debug)]
struct BoundedRingBuffer<T> {
  capacity: usize,
  entries: VecDeque<T>,
  dropped_count: u64,
}

impl<T: Clone> BoundedRingBuffer<T> {
  fn new(capacity: usize) -> Self {
    Self {
      capacity,
      entries: VecDeque::with_capacity(capacity.min(1024)),
      dropped_count: 0,
    }
  }

  fn push(&mut self, item: T) {
    if self.capacity == 0 {
      self.dropped_count = self.dropped_count.saturating_add(1);
      return;
    }
    while self.entries.len() >= self.capacity {
      self.entries.pop_front();
      self.dropped_count = self.dropped_count.saturating_add(1);
    }
    self.entries.push_back(item);
  }

  fn snapshot(&self) -> Vec<T> {
    self.entries.iter().cloned().collect()
  }

  fn clear(&mut self) {
    self.entries.clear();
  }

  fn len(&self) -> usize {
    self.entries.len()
  }

  fn dropped_count(&self) -> u64 {
    self.dropped_count
  }
}

#[derive(Debug)]
struct CdpMethodResult {
  success: bool,
  result: Vec<u8>,
}

#[derive(Clone, Debug)]
struct TrackedRequestMeta {
  url: String,
  method: Option<String>,
}

#[derive(Debug)]
struct BoundedRequestMetaMap {
  capacity: usize,
  order: VecDeque<String>,
  entries: HashMap<String, TrackedRequestMeta>,
}

impl BoundedRequestMetaMap {
  fn new(capacity: usize) -> Self {
    Self {
      capacity,
      order: VecDeque::with_capacity(capacity.min(1024)),
      entries: HashMap::new(),
    }
  }

  fn insert(&mut self, request_id: String, meta: TrackedRequestMeta) {
    if self.capacity == 0 || request_id.is_empty() {
      return;
    }
    if !self.entries.contains_key(&request_id) {
      while self.order.len() >= self.capacity {
        if let Some(oldest) = self.order.pop_front() {
          self.entries.remove(&oldest);
        }
      }
      self.order.push_back(request_id.clone());
    }
    self.entries.insert(request_id, meta);
  }

  fn get(&self, request_id: &str) -> Option<&TrackedRequestMeta> {
    self.entries.get(request_id)
  }
}

struct CdpBridgeState {
  pending: Mutex<HashMap<i32, mpsc::Sender<CdpMethodResult>>>,
  console_logs: Mutex<BoundedRingBuffer<ConsoleLogEntry>>,
  network_logs: Mutex<BoundedRingBuffer<NetworkLogEntry>>,
  request_meta: Mutex<BoundedRequestMetaMap>,
}

impl CdpBridgeState {
  fn new(max_console_logs: usize, max_network_logs: usize) -> Self {
    let meta_capacity = max_network_logs.saturating_mul(2).max(128);
    Self {
      pending: Mutex::new(HashMap::new()),
      console_logs: Mutex::new(BoundedRingBuffer::new(max_console_logs)),
      network_logs: Mutex::new(BoundedRingBuffer::new(max_network_logs)),
      request_meta: Mutex::new(BoundedRequestMetaMap::new(meta_capacity)),
    }
  }

  fn register_pending(&self, message_id: i32) -> mpsc::Receiver<CdpMethodResult> {
    let (tx, rx) = mpsc::channel();
    self.pending.lock().unwrap().insert(message_id, tx);
    rx
  }

  fn remove_pending(&self, message_id: i32) {
    self.pending.lock().unwrap().remove(&message_id);
  }

  fn handle_protocol(&self, protocol: DevToolsProtocol) {
    match protocol {
      DevToolsProtocol::MethodResult {
        message_id,
        success,
        result,
      } => {
        if let Some(tx) = self.pending.lock().unwrap().remove(&message_id) {
          let _ = tx.send(CdpMethodResult { success, result });
        }
      }
      DevToolsProtocol::Event { method, params } => {
        self.handle_event(&method, &params);
      }
      DevToolsProtocol::Message(_) => {}
    }
  }

  fn handle_event(&self, method: &str, params: &[u8]) {
    match method {
      "Runtime.consoleAPICalled" => {
        if let Some(entry) = parse_console_api_called(params) {
          self.console_logs.lock().unwrap().push(entry);
        }
      }
      "Runtime.exceptionThrown" => {
        if let Some(entry) = parse_exception_thrown(params) {
          self.console_logs.lock().unwrap().push(entry);
        }
      }
      "Log.entryAdded" => {
        if let Some(entry) = parse_log_entry_added(params) {
          self.console_logs.lock().unwrap().push(entry);
        }
      }
      "Network.requestWillBeSent" => {
        if let Some(entry) = parse_network_request(params) {
          self.request_meta.lock().unwrap().insert(
            entry.request_id.clone(),
            TrackedRequestMeta {
              url: entry.url.clone(),
              method: entry.method.clone(),
            },
          );
          self.network_logs.lock().unwrap().push(entry);
        }
      }
      "Network.responseReceived" => {
        if let Some(mut entry) = parse_network_response(params) {
          if let Some(meta) = self.request_meta.lock().unwrap().get(&entry.request_id) {
            if entry.method.is_none() {
              entry.method.clone_from(&meta.method);
            }
            if entry.url.is_empty() {
              entry.url.clone_from(&meta.url);
            }
          }
          self.network_logs.lock().unwrap().push(entry);
        }
      }
      "Network.loadingFailed" => {
        if let Some(mut entry) = parse_network_failed(params) {
          if let Some(meta) = self.request_meta.lock().unwrap().get(&entry.request_id) {
            entry.url.clone_from(&meta.url);
            entry.method.clone_from(&meta.method);
          }
          self.network_logs.lock().unwrap().push(entry);
        }
      }
      _ => {}
    }
  }
}

fn parse_console_api_called(params: &[u8]) -> Option<ConsoleLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let level = value
    .get("type")
    .and_then(Value::as_str)
    .unwrap_or("log")
    .to_string();
  let timestamp = value.get("timestamp").and_then(Value::as_f64);

  let text = value
    .get("args")
    .and_then(Value::as_array)
    .map(|args| {
      args
        .iter()
        .map(format_remote_object)
        .collect::<Vec<_>>()
        .join(" ")
    })
    .unwrap_or_default();

  let top_frame = value
    .get("stackTrace")
    .and_then(|st| st.get("callFrames"))
    .and_then(Value::as_array)
    .and_then(|frames| frames.first());
  let url = top_frame
    .and_then(|frame| frame.get("url"))
    .and_then(Value::as_str)
    .filter(|u| !u.is_empty())
    .map(ToOwned::to_owned);
  let line_number = top_frame
    .and_then(|frame| frame.get("lineNumber"))
    .and_then(Value::as_u64);

  Some(ConsoleLogEntry {
    source: "console".to_string(),
    level,
    text,
    timestamp,
    url,
    line_number,
  })
}

fn format_remote_object(obj: &Value) -> String {
  if let Some(value) = obj.get("value") {
    match value {
      Value::String(s) => s.clone(),
      other => other.to_string(),
    }
  } else if let Some(desc) = obj.get("description").and_then(Value::as_str) {
    desc.to_string()
  } else if let Some(unserializable) = obj.get("unserializableValue").and_then(Value::as_str) {
    unserializable.to_string()
  } else if let Some(kind) = obj.get("type").and_then(Value::as_str) {
    kind.to_string()
  } else {
    obj.to_string()
  }
}

fn parse_exception_thrown(params: &[u8]) -> Option<ConsoleLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let details = value.get("exceptionDetails")?;
  let timestamp = value.get("timestamp").and_then(Value::as_f64);

  let headline = details
    .get("text")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|s| !s.is_empty());
  let ex_desc = details
    .get("exception")
    .map(format_remote_object)
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

  let text = match (headline, ex_desc) {
    (Some(h), Some(d)) if d.contains(h) => d,
    (Some(h), Some(d)) => format!("{h}: {d}"),
    (Some(h), None) => h.to_string(),
    (None, Some(d)) => d,
    (None, None) => "Uncaught exception".to_string(),
  };

  let top_frame = details
    .get("stackTrace")
    .and_then(|st| st.get("callFrames"))
    .and_then(Value::as_array)
    .and_then(|frames| frames.first());
  let url = details
    .get("url")
    .and_then(Value::as_str)
    .filter(|u| !u.is_empty())
    .or_else(|| {
      top_frame
        .and_then(|frame| frame.get("url"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    })
    .map(ToOwned::to_owned);
  let line_number = details
    .get("lineNumber")
    .and_then(Value::as_u64)
    .or_else(|| {
      top_frame
        .and_then(|frame| frame.get("lineNumber"))
        .and_then(Value::as_u64)
    });

  Some(ConsoleLogEntry {
    source: "exception".to_string(),
    level: "error".to_string(),
    text,
    timestamp,
    url,
    line_number,
  })
}

fn parse_log_entry_added(params: &[u8]) -> Option<ConsoleLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let entry = value.get("entry")?;
  let source = entry
    .get("source")
    .and_then(Value::as_str)
    .unwrap_or("log")
    .to_string();
  let level = entry
    .get("level")
    .and_then(Value::as_str)
    .unwrap_or("info")
    .to_string();
  let text = entry
    .get("text")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let timestamp = entry.get("timestamp").and_then(Value::as_f64);
  let url = entry
    .get("url")
    .and_then(Value::as_str)
    .filter(|u| !u.is_empty())
    .map(ToOwned::to_owned);
  let line_number = entry.get("lineNumber").and_then(Value::as_u64);

  Some(ConsoleLogEntry {
    source,
    level,
    text,
    timestamp,
    url,
    line_number,
  })
}

fn parse_network_request(params: &[u8]) -> Option<NetworkLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let request_id = value
    .get("requestId")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let request = value.get("request")?;
  let url = request
    .get("url")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let method = request
    .get("method")
    .and_then(Value::as_str)
    .map(ToOwned::to_owned);
  let resource_type = value
    .get("type")
    .and_then(Value::as_str)
    .map(ToOwned::to_owned);
  let timestamp = value.get("timestamp").and_then(Value::as_f64);

  Some(NetworkLogEntry {
    kind: "request".to_string(),
    request_id,
    url,
    method,
    resource_type,
    status: None,
    status_text: None,
    mime_type: None,
    error_text: None,
    timestamp,
  })
}

fn parse_network_response(params: &[u8]) -> Option<NetworkLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let request_id = value
    .get("requestId")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let response = value.get("response")?;
  let url = response
    .get("url")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let status = response.get("status").and_then(Value::as_u64);
  let status_text = response
    .get("statusText")
    .and_then(Value::as_str)
    .filter(|s| !s.is_empty())
    .map(ToOwned::to_owned);
  let mime_type = response
    .get("mimeType")
    .and_then(Value::as_str)
    .filter(|s| !s.is_empty())
    .map(ToOwned::to_owned);
  let resource_type = value
    .get("type")
    .and_then(Value::as_str)
    .map(ToOwned::to_owned);
  let timestamp = value.get("timestamp").and_then(Value::as_f64);

  Some(NetworkLogEntry {
    kind: "response".to_string(),
    request_id,
    url,
    method: None,
    resource_type,
    status,
    status_text,
    mime_type,
    error_text: None,
    timestamp,
  })
}

fn parse_network_failed(params: &[u8]) -> Option<NetworkLogEntry> {
  let value: Value = serde_json::from_slice(params).ok()?;
  let request_id = value
    .get("requestId")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let resource_type = value
    .get("type")
    .and_then(Value::as_str)
    .map(ToOwned::to_owned);
  let timestamp = value.get("timestamp").and_then(Value::as_f64);

  let error_text = value
    .get("errorText")
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(ToOwned::to_owned)
    .or_else(|| {
      if value.get("canceled").and_then(Value::as_bool) == Some(true) {
        Some("canceled".to_string())
      } else {
        value
          .get("blockedReason")
          .and_then(Value::as_str)
          .map(|r| format!("blocked: {r}"))
      }
    });

  Some(NetworkLogEntry {
    kind: "failed".to_string(),
    request_id,
    url: String::new(),
    method: None,
    resource_type,
    status: None,
    status_text: None,
    mime_type: None,
    error_text,
    timestamp,
  })
}

/// Extension trait for starting the native CDP MCP bridge on a Tauri webview or webview window.
pub trait WebviewMcpBridgeExt {
  /// Starts the loopback HTTP JSON-RPC 2.0 MCP bridge for this webview.
  fn start_mcp_bridge(&self, config: McpBridgeConfig) -> Result<McpBridgeHandle, McpBridgeError>;
}

impl<R: Runtime> WebviewMcpBridgeExt for Webview<R>
where
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  fn start_mcp_bridge(&self, config: McpBridgeConfig) -> Result<McpBridgeHandle, McpBridgeError> {
    start_mcp_bridge(self, config)
  }
}

impl<R: Runtime> WebviewMcpBridgeExt for WebviewWindow<R>
where
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  fn start_mcp_bridge(&self, config: McpBridgeConfig) -> Result<McpBridgeHandle, McpBridgeError> {
    start_mcp_bridge(self.as_ref(), config)
  }
}

/// Starts the loopback HTTP JSON-RPC 2.0 MCP bridge attached to `webview`.
pub fn start_mcp_bridge<R>(
  webview: &Webview<R>,
  config: McpBridgeConfig,
) -> Result<McpBridgeHandle, McpBridgeError>
where
  R: Runtime,
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  config.validate()?;

  let state = Arc::new(CdpBridgeState::new(
    config.max_console_logs,
    config.max_network_logs,
  ));

  let observer_state = Arc::clone(&state);
  webview.on_dev_tools_protocol(move |protocol| {
    observer_state.handle_protocol(protocol);
  })?;

  enable_cdp_domain(webview, "Runtime.enable");
  enable_cdp_domain(webview, "Log.enable");
  enable_cdp_domain(webview, "Network.enable");

  let bind_addr = SocketAddr::from(([127, 0, 0, 1], config.port));
  let listener = TcpListener::bind(bind_addr).map_err(McpBridgeError::BindFailed)?;
  let local_addr = listener.local_addr().map_err(McpBridgeError::BindFailed)?;

  let backend: Arc<dyn McpBackend> = Arc::new(CefMcpBackend {
    webview: webview.clone(),
    state,
    cdp_timeout: config.cdp_timeout,
  });

  let shutdown = Arc::new(AtomicBool::new(false));
  let server_shutdown = Arc::clone(&shutdown);
  let server_token = config.auth_token.clone();

  let thread = std::thread::Builder::new()
    .name("cef-mcp-bridge".to_string())
    .spawn(move || {
      run_accept_loop(listener, server_shutdown, server_token, backend);
    })
    .map_err(McpBridgeError::BindFailed)?;

  let app_name = webview.app_handle().package_info().name.clone();
  let window_label = webview.label().to_string();
  let session_file = write_session_discovery_file(
    &app_name,
    &window_label,
    local_addr,
    config.auth_token.as_deref(),
  );

  log::info!(
    "CEF MCP bridge listening on http://{}/mcp (auth_token={}, session_file={})",
    local_addr,
    if config.auth_token.is_some() {
      "enabled"
    } else {
      "none"
    },
    session_file
      .as_ref()
      .map(|p| p.display().to_string())
      .unwrap_or_else(|| "none".to_string())
  );

  Ok(McpBridgeHandle {
    addr: local_addr,
    auth_token: config.auth_token,
    shutdown,
    thread: Some(thread),
    session_file,
  })
}

/// Starts the native CDP MCP bridge when opted in via `CTAURI_MCP_BRIDGE=1` (e.g. `tauri dev --mcp`).
///
/// Reads optional `CTAURI_MCP_PORT` (defaults to `0`, ephemeral) and `CTAURI_MCP_TOKEN`.
/// Returns `None` if `CTAURI_MCP_BRIDGE` is not enabled. In release builds, this still enforces
/// `McpBridgeConfig`'s security guard (requiring an explicit `CTAURI_MCP_ALLOW_RELEASE=1` and a
/// non-empty `CTAURI_MCP_TOKEN`).
pub fn start_mcp_bridge_from_env<R>(
  webview: &Webview<R>,
) -> Option<Result<McpBridgeHandle, McpBridgeError>>
where
  R: Runtime,
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  let enabled = std::env::var("CTAURI_MCP_BRIDGE")
    .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    .unwrap_or(false);
  if !enabled {
    return None;
  }

  let port = std::env::var("CTAURI_MCP_PORT")
    .ok()
    .and_then(|v| v.trim().parse::<u16>().ok())
    .unwrap_or(0);
  let token = std::env::var("CTAURI_MCP_TOKEN")
    .ok()
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty());

  let allow_release = if cfg!(debug_assertions) {
    false
  } else {
    std::env::var("CTAURI_MCP_ALLOW_RELEASE")
      .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
      .unwrap_or(false)
  };

  let mut config = McpBridgeConfig::default();
  config.enabled = true;
  config.port = port;
  config.allow_in_release = allow_release;
  config.auth_token = token;

  Some(start_mcp_bridge(webview, config))
}

fn resolve_session_discovery_path(
  dir: &std::path::Path,
  pid: u32,
  window_label: &str,
  port: u16,
) -> std::path::PathBuf {
  let safe_label: String = window_label
    .chars()
    .map(|c| {
      if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
        c
      } else {
        '_'
      }
    })
    .collect();
  let safe_label = if safe_label.is_empty() {
    "webview".to_string()
  } else {
    safe_label
  };
  let primary_path = dir.join(format!("{pid}-{safe_label}.json"));
  if primary_path.exists() {
    dir.join(format!("{pid}-{safe_label}-{port}.json"))
  } else {
    primary_path
  }
}

fn write_session_discovery_file(
  app_name: &str,
  window_label: &str,
  addr: SocketAddr,
  token: Option<&str>,
) -> Option<std::path::PathBuf> {
  let dir = dirs::home_dir()?.join(".ctauri").join("mcp");
  if std::fs::create_dir_all(&dir).is_err() {
    return None;
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
  }

  let pid = std::process::id();
  let path = resolve_session_discovery_path(&dir, pid, window_label, addr.port());
  let started_at_epoch_secs = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0);

  let payload = json!({
    "pid": pid,
    "app_name": app_name,
    "window_label": window_label,
    "addr": addr.to_string(),
    "token": token,
    "started_at_epoch_secs": started_at_epoch_secs,
  });

  if std::fs::write(&path, serde_json::to_vec_pretty(&payload).ok()?).is_err() {
    return None;
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
  }
  Some(path)
}

fn enable_cdp_domain<R>(webview: &Webview<R>, method: &str)
where
  R: Runtime,
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  let Ok(message_id) = allocate_devtools_message_id() else {
    log::warn!("failed to allocate DevTools message id for {method}");
    return;
  };
  let payload = json!({
    "id": message_id,
    "method": method,
    "params": {}
  });
  if let Ok(bytes) = serde_json::to_vec(&payload)
    && let Err(err) = webview.send_dev_tools_message(&bytes)
  {
    log::warn!("failed to send {method} to CEF DevTools agent: {err}");
  }
}

enum ToolCallOutcome {
  Success(Value),
  ToolError(String),
  InvalidParams(String),
}

trait McpBackend: Send + Sync + 'static {
  fn call_tool(&self, name: &str, args: Value) -> ToolCallOutcome;
}

struct CefMcpBackend<R: Runtime> {
  webview: Webview<R>,
  state: Arc<CdpBridgeState>,
  cdp_timeout: Duration,
}

struct ElementRect {
  x: f64,
  y: f64,
  doc_x: f64,
  doc_y: f64,
  width: f64,
  height: f64,
  cx: f64,
  cy: f64,
}

impl<R> CefMcpBackend<R>
where
  R: Runtime,
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  fn call_cdp(&self, method: &str, params: Value) -> Result<Value, McpBridgeError> {
    let message_id = allocate_devtools_message_id()?;
    let rx = self.state.register_pending(message_id);
    let request = json!({
      "id": message_id,
      "method": method,
      "params": params,
    });
    let bytes = serde_json::to_vec(&request)
      .map_err(|err| McpBridgeError::InvalidResponse(err.to_string()))?;

    if let Err(err) = self.webview.send_dev_tools_message(&bytes) {
      self.state.remove_pending(message_id);
      return Err(err.into());
    }

    let response = match rx.recv_timeout(self.cdp_timeout) {
      Ok(res) => res,
      Err(_) => {
        self.state.remove_pending(message_id);
        return Err(McpBridgeError::CdpTimeout {
          method: method.to_string(),
        });
      }
    };

    let parsed: Value = if response.result.is_empty() {
      json!({})
    } else {
      serde_json::from_slice(&response.result).unwrap_or_else(|_| {
        Value::String(String::from_utf8_lossy(&response.result).into_owned())
      })
    };

    if !response.success {
      let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| parsed.to_string());
      return Err(McpBridgeError::CdpProtocol {
        method: method.to_string(),
        message,
      });
    }

    Ok(parsed)
  }

  fn eval_js(&self, args: &Value) -> ToolCallOutcome {
    let Some(expression) = args.get("expression").and_then(Value::as_str) else {
      return ToolCallOutcome::InvalidParams("missing required string field 'expression'".into());
    };
    let await_promise = args
      .get("await_promise")
      .and_then(Value::as_bool)
      .unwrap_or(true);
    let return_by_value = args
      .get("return_by_value")
      .and_then(Value::as_bool)
      .unwrap_or(true);

    let result = match self.call_cdp(
      "Runtime.evaluate",
      json!({
        "expression": expression,
        "awaitPromise": await_promise,
        "returnByValue": return_by_value,
      }),
    ) {
      Ok(val) => val,
      Err(err) => return ToolCallOutcome::ToolError(err.to_string()),
    };

    if let Some(exception) = result.get("exceptionDetails") {
      let msg = exception
        .get("exception")
        .and_then(|ex| ex.get("description"))
        .and_then(Value::as_str)
        .or_else(|| exception.get("text").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| exception.to_string());
      return ToolCallOutcome::ToolError(format!("JavaScript exception: {msg}"));
    }

    let remote_obj = result.get("result").cloned().unwrap_or(result);
    let text = serde_json::to_string_pretty(&remote_obj).unwrap_or_else(|_| remote_obj.to_string());
    ToolCallOutcome::Success(text_tool_result(text))
  }

  fn resolve_element_rect(
    &self,
    selector: &str,
    focus: bool,
  ) -> Result<ElementRect, ToolCallOutcome> {
    let selector_json = serde_json::to_string(selector).unwrap_or_else(|_| "null".to_string());
    let script = format!(
      r#"(() => {{
  const selector = {selector_json};
  const el = document.querySelector(selector);
  if (!el) return {{ found: false }};
  el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) {{
    return {{ found: true, zeroSize: true }};
  }}
  if ({focus} && typeof el.focus === 'function') {{
    el.focus({{ preventScroll: true }});
  }}
  return {{
    found: true,
    zeroSize: false,
    x: rect.left,
    y: rect.top,
    docX: rect.left + window.scrollX,
    docY: rect.top + window.scrollY,
    width: rect.width,
    height: rect.height,
    cx: rect.left + rect.width / 2,
    cy: rect.top + rect.height / 2,
  }};
}})()"#
    );

    let eval_result = self
      .call_cdp(
        "Runtime.evaluate",
        json!({
          "expression": script,
          "returnByValue": true,
          "awaitPromise": false,
        }),
      )
      .map_err(|err| ToolCallOutcome::ToolError(err.to_string()))?;

    if let Some(exception) = eval_result.get("exceptionDetails") {
      return Err(ToolCallOutcome::ToolError(format!(
        "Selector lookup failed: {exception}"
      )));
    }

    let val = eval_result
      .get("result")
      .and_then(|r| r.get("value"))
      .unwrap_or(&eval_result);

    if val.get("found").and_then(Value::as_bool) != Some(true) {
      return Err(ToolCallOutcome::ToolError(format!(
        "No element matches selector '{selector}'"
      )));
    }
    if val.get("zeroSize").and_then(Value::as_bool) == Some(true) {
      return Err(ToolCallOutcome::ToolError(format!(
        "Element '{selector}' has zero size and cannot be targeted"
      )));
    }

    let (Some(x), Some(y), Some(doc_x), Some(doc_y), Some(width), Some(height), Some(cx), Some(cy)) = (
      val.get("x").and_then(Value::as_f64),
      val.get("y").and_then(Value::as_f64),
      val.get("docX").and_then(Value::as_f64),
      val.get("docY").and_then(Value::as_f64),
      val.get("width").and_then(Value::as_f64),
      val.get("height").and_then(Value::as_f64),
      val.get("cx").and_then(Value::as_f64),
      val.get("cy").and_then(Value::as_f64),
    ) else {
      return Err(ToolCallOutcome::ToolError(format!(
        "Failed to resolve bounding box for selector '{selector}'"
      )));
    };

    Ok(ElementRect {
      x,
      y,
      doc_x,
      doc_y,
      width,
      height,
      cx,
      cy,
    })
  }

  fn dispatch_mouse_click(
    &self,
    x: f64,
    y: f64,
    button: &str,
    buttons_mask: i64,
    click_count: u64,
    modifiers: i64,
  ) -> Result<(), McpBridgeError> {
    self.call_cdp(
      "Input.dispatchMouseEvent",
      json!({
        "type": "mouseMoved",
        "x": x,
        "y": y,
        "button": "none",
        "buttons": 0,
        "modifiers": modifiers,
      }),
    )?;

    self.call_cdp(
      "Input.dispatchMouseEvent",
      json!({
        "type": "mousePressed",
        "x": x,
        "y": y,
        "button": button,
        "buttons": buttons_mask,
        "clickCount": click_count,
        "modifiers": modifiers,
      }),
    )?;

    self.call_cdp(
      "Input.dispatchMouseEvent",
      json!({
        "type": "mouseReleased",
        "x": x,
        "y": y,
        "button": button,
        "buttons": 0,
        "clickCount": click_count,
        "modifiers": modifiers,
      }),
    )?;

    Ok(())
  }

  fn dom_snapshot(&self, args: &Value) -> ToolCallOutcome {
    let selector = args.get("selector").and_then(Value::as_str);
    let max_html_chars = args
      .get("max_html_chars")
      .and_then(Value::as_u64)
      .map(|v| v as usize)
      .unwrap_or(DEFAULT_DOM_MAX_CHARS);
    let include_interactive = args
      .get("include_interactive")
      .and_then(Value::as_bool)
      .unwrap_or(true);

    let selector_json = serde_json::to_string(&selector).unwrap_or_else(|_| "null".to_string());
    let script = format!(
      r#"(() => {{
  const selector = {selector_json};
  const maxChars = {max_html_chars};
  const includeInteractive = {include_interactive};
  const root = selector ? document.querySelector(selector) : document.documentElement;
  if (!root) {{
    return {{ found: false, selector, url: location.href, title: document.title }};
  }}
  const html = root.outerHTML || "";
  const truncated = html.length > maxChars;
  const interactive = includeInteractive
    ? Array.from(root.querySelectorAll("a,button,input,select,textarea,[role],[tabindex]"))
        .filter((el) => {{
          const rect = el.getBoundingClientRect();
          if (rect.width <= 0 || rect.height <= 0) return false;
          const style = getComputedStyle(el);
          return style.display !== "none" && style.visibility !== "hidden";
        }})
        .slice(0, 200)
        .map((el) => {{
          const rect = el.getBoundingClientRect();
          const inputType = el.getAttribute("type") || undefined;
          const isPassword = inputType && inputType.toLowerCase() === "password";
          const rawValue = typeof el.value === "string" && !isPassword ? el.value : undefined;
          return {{
            tag: el.tagName.toLowerCase(),
            id: el.id || undefined,
            role: el.getAttribute("role") || undefined,
            ariaLabel: el.getAttribute("aria-label") || undefined,
            name: el.getAttribute("name") || undefined,
            type: inputType,
            placeholder: el.getAttribute("placeholder") || undefined,
            value: rawValue ? rawValue.slice(0, 120) : undefined,
            disabled: el.disabled === true || el.getAttribute("aria-disabled") === "true" || undefined,
            checked: typeof el.checked === "boolean" ? el.checked : undefined,
            expanded: el.getAttribute("aria-expanded") || undefined,
            text: (el.innerText || rawValue || "").trim().slice(0, 120) || undefined,
            cx: Math.round(rect.left + rect.width / 2),
            cy: Math.round(rect.top + rect.height / 2),
            rect: {{
              x: Math.round(rect.x),
              y: Math.round(rect.y),
              width: Math.round(rect.width),
              height: Math.round(rect.height),
            }},
          }};
        }})
    : [];
  return {{
    found: true,
    url: location.href,
    title: document.title,
    outerHtmlLength: html.length,
    truncated,
    outerHtml: truncated ? html.slice(0, maxChars) : html,
    interactive,
  }};
}})()"#
    );

    let eval_result = match self.call_cdp(
      "Runtime.evaluate",
      json!({
        "expression": script,
        "returnByValue": true,
        "awaitPromise": false,
      }),
    ) {
      Ok(val) => val,
      Err(err) => return ToolCallOutcome::ToolError(err.to_string()),
    };

    if let Some(exception) = eval_result.get("exceptionDetails") {
      return ToolCallOutcome::ToolError(format!("DOM snapshot failed: {exception}"));
    }

    let snapshot = eval_result
      .get("result")
      .and_then(|r| r.get("value"))
      .cloned()
      .unwrap_or(eval_result);

    let text = serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| snapshot.to_string());
    ToolCallOutcome::Success(text_tool_result(text))
  }

  fn screenshot(&self, args: &Value) -> ToolCallOutcome {
    let format = args
      .get("format")
      .and_then(Value::as_str)
      .unwrap_or("png");
    let mime_type = match format {
      "png" => "image/png",
      "jpeg" => "image/jpeg",
      "webp" => "image/webp",
      other => {
        return ToolCallOutcome::InvalidParams(format!(
          "unsupported screenshot format '{other}'; expected 'png', 'jpeg', or 'webp'"
        ));
      }
    };

    let mut params = serde_json::Map::new();
    params.insert("format".to_string(), json!(format));
    if let Some(quality) = args.get("quality").and_then(Value::as_u64) {
      if quality > 100 {
        return ToolCallOutcome::InvalidParams("quality must be between 0 and 100".into());
      }
      params.insert("quality".to_string(), json!(quality));
    }
    params.insert(
      "fromSurface".to_string(),
      json!(args.get("from_surface").and_then(Value::as_bool).unwrap_or(true)),
    );
    let beyond_viewport = args
      .get("capture_beyond_viewport")
      .and_then(Value::as_bool)
      .unwrap_or(false);
    if args.get("capture_beyond_viewport").is_some() {
      params.insert("captureBeyondViewport".to_string(), json!(beyond_viewport));
    }

    if let Some(clip) = args.get("clip") {
      let Some(clip_obj) = clip.as_object() else {
        return ToolCallOutcome::InvalidParams("'clip' must be an object".into());
      };
      let (Some(x), Some(y), Some(width), Some(height)) = (
        clip_obj.get("x").and_then(Value::as_f64),
        clip_obj.get("y").and_then(Value::as_f64),
        clip_obj.get("width").and_then(Value::as_f64),
        clip_obj.get("height").and_then(Value::as_f64),
      ) else {
        return ToolCallOutcome::InvalidParams(
          "'clip' requires numeric fields 'x', 'y', 'width', and 'height'".into(),
        );
      };
      let scale = clip_obj.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
      if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || !scale.is_finite()
      {
        return ToolCallOutcome::InvalidParams("'clip' fields must be finite numbers".into());
      }
      if width <= 0.0 || height <= 0.0 || scale <= 0.0 {
        return ToolCallOutcome::InvalidParams(
          "'clip' width, height, and scale must be > 0".into(),
        );
      }
      params.insert(
        "clip".to_string(),
        json!({ "x": x, "y": y, "width": width, "height": height, "scale": scale }),
      );
    } else if let Some(selector) = args
      .get("selector")
      .and_then(Value::as_str)
      .map(str::trim)
      .filter(|s| !s.is_empty())
    {
      let rect = match self.resolve_element_rect(selector, false) {
        Ok(rect) => rect,
        Err(outcome) => return outcome,
      };
      let (clip_x, clip_y) = if beyond_viewport {
        (rect.doc_x, rect.doc_y)
      } else {
        (rect.x, rect.y)
      };
      params.insert(
        "clip".to_string(),
        json!({ "x": clip_x, "y": clip_y, "width": rect.width, "height": rect.height, "scale": 1.0 }),
      );
    }

    let result = match self.call_cdp("Page.captureScreenshot", Value::Object(params)) {
      Ok(val) => val,
      Err(err) => return ToolCallOutcome::ToolError(err.to_string()),
    };

    let Some(data) = result.get("data").and_then(Value::as_str) else {
      return ToolCallOutcome::ToolError("Page.captureScreenshot response missing 'data'".into());
    };

    ToolCallOutcome::Success(json!({
      "content": [{
        "type": "image",
        "data": data,
        "mimeType": mime_type,
      }],
      "isError": false,
    }))
  }

  fn console_logs(&self, args: &Value) -> ToolCallOutcome {
    let level_filter = args.get("level").and_then(Value::as_str);
    let limit = args.get("limit").and_then(Value::as_u64).map(|v| v as usize);
    let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);

    let mut guard = self.state.console_logs.lock().unwrap();
    let total_buffered = guard.len();
    let dropped_count = guard.dropped_count();
    let mut entries: Vec<ConsoleLogEntry> = guard
      .snapshot()
      .into_iter()
      .filter(|entry| match level_filter {
        Some(level) => entry.level.eq_ignore_ascii_case(level),
        None => true,
      })
      .collect();
    if let Some(limit) = limit
      && entries.len() > limit
    {
      let start = entries.len() - limit;
      entries.drain(..start);
    }
    if clear {
      guard.clear();
    }

    let payload = json!({
      "entries": entries,
      "total_buffered": total_buffered,
      "dropped_count": dropped_count,
    });
    ToolCallOutcome::Success(text_tool_result(
      serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
    ))
  }

  fn network_logs(&self, args: &Value) -> ToolCallOutcome {
    let url_contains = args.get("url_contains").and_then(Value::as_str);
    let method_filter = args.get("method").and_then(Value::as_str);
    let kind_filter = args.get("kind").and_then(Value::as_str);
    let status_filter = args.get("status").and_then(Value::as_u64);
    let resource_type_filter = args.get("resource_type").and_then(Value::as_str);
    let limit = args.get("limit").and_then(Value::as_u64).map(|v| v as usize);
    let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);

    let mut guard = self.state.network_logs.lock().unwrap();
    let total_buffered = guard.len();
    let dropped_count = guard.dropped_count();
    let mut entries: Vec<NetworkLogEntry> = guard
      .snapshot()
      .into_iter()
      .filter(|entry| {
        let url_ok = url_contains.is_none_or(|needle| entry.url.contains(needle));
        let method_ok = method_filter.is_none_or(|expected| {
          entry
            .method
            .as_deref()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        });
        let kind_ok = kind_filter.is_none_or(|expected| entry.kind.eq_ignore_ascii_case(expected));
        let status_ok = status_filter.is_none_or(|expected| entry.status == Some(expected));
        let resource_type_ok = resource_type_filter.is_none_or(|expected| {
          entry
            .resource_type
            .as_deref()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        });
        url_ok && method_ok && kind_ok && status_ok && resource_type_ok
      })
      .collect();
    if let Some(limit) = limit
      && entries.len() > limit
    {
      let start = entries.len() - limit;
      entries.drain(..start);
    }
    if clear {
      guard.clear();
    }

    let payload = json!({
      "entries": entries,
      "total_buffered": total_buffered,
      "dropped_count": dropped_count,
    });
    ToolCallOutcome::Success(text_tool_result(
      serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
    ))
  }

  fn click(&self, args: &Value) -> ToolCallOutcome {
    let selector = args
      .get("selector")
      .and_then(Value::as_str)
      .map(str::trim)
      .filter(|s| !s.is_empty());

    let (x, y) = if let Some(sel) = selector {
      match self.resolve_element_rect(sel, false) {
        Ok(rect) => (rect.cx, rect.cy),
        Err(outcome) => return outcome,
      }
    } else {
      let Some(x) = args.get("x").and_then(Value::as_f64) else {
        return ToolCallOutcome::InvalidParams(
          "provide either 'selector' or numeric coordinates 'x' and 'y'".into(),
        );
      };
      let Some(y) = args.get("y").and_then(Value::as_f64) else {
        return ToolCallOutcome::InvalidParams(
          "provide either 'selector' or numeric coordinates 'x' and 'y'".into(),
        );
      };
      if !x.is_finite() || !y.is_finite() {
        return ToolCallOutcome::InvalidParams("coordinates 'x' and 'y' must be finite".into());
      }
      (x, y)
    };

    let button = args
      .get("button")
      .and_then(Value::as_str)
      .unwrap_or("left");
    let buttons_mask = match button {
      "left" => 1,
      "right" => 2,
      "middle" => 4,
      other => {
        return ToolCallOutcome::InvalidParams(format!(
          "unsupported mouse button '{other}'; expected 'left', 'right', or 'middle'"
        ));
      }
    };
    let click_count = args
      .get("click_count")
      .and_then(Value::as_u64)
      .unwrap_or(1)
      .max(1);
    let modifiers = match parse_modifiers(args.get("modifiers")) {
      Ok(m) => m,
      Err(msg) => return ToolCallOutcome::InvalidParams(msg),
    };

    if let Err(err) = self.dispatch_mouse_click(x, y, button, buttons_mask, click_count, modifiers)
    {
      return ToolCallOutcome::ToolError(err.to_string());
    }

    let payload = json!({
      "clicked": true,
      "selector": selector,
      "x": x,
      "y": y,
      "button": button,
      "click_count": click_count,
    });
    ToolCallOutcome::Success(text_tool_result(payload.to_string()))
  }

  fn type_text(&self, args: &Value) -> ToolCallOutcome {
    let Some(text) = args.get("text").and_then(Value::as_str) else {
      return ToolCallOutcome::InvalidParams("missing required string field 'text'".into());
    };
    let selector = args
      .get("selector")
      .and_then(Value::as_str)
      .map(str::trim)
      .filter(|s| !s.is_empty());

    if let Some(sel) = selector {
      let rect = match self.resolve_element_rect(sel, true) {
        Ok(rect) => rect,
        Err(outcome) => return outcome,
      };
      if let Err(err) = self.dispatch_mouse_click(rect.cx, rect.cy, "left", 1, 1, 0) {
        return ToolCallOutcome::ToolError(err.to_string());
      }
    }

    if let Err(err) = self.call_cdp("Input.insertText", json!({ "text": text })) {
      return ToolCallOutcome::ToolError(err.to_string());
    }

    let payload = json!({
      "inserted_chars": text.chars().count(),
      "selector": selector,
    });
    ToolCallOutcome::Success(text_tool_result(payload.to_string()))
  }

  fn press_key(&self, args: &Value) -> ToolCallOutcome {
    let Some(raw_key) = args.get("key").and_then(Value::as_str) else {
      return ToolCallOutcome::InvalidParams("missing required string field 'key'".into());
    };
    if raw_key.is_empty() {
      return ToolCallOutcome::InvalidParams("'key' must not be empty".into());
    }

    let modifiers = match parse_modifiers(args.get("modifiers")) {
      Ok(m) => m,
      Err(msg) => return ToolCallOutcome::InvalidParams(msg),
    };

    let selector = args
      .get("selector")
      .and_then(Value::as_str)
      .map(str::trim)
      .filter(|s| !s.is_empty());

    if let Some(sel) = selector {
      if let Err(outcome) = self.resolve_element_rect(sel, true) {
        return outcome;
      }
    }

    let spec = resolve_key_spec(raw_key);
    let has_non_shift_modifier = (modifiers & !8) != 0;
    let send_text = spec.text.as_deref().filter(|_| !has_non_shift_modifier);

    let mut down_params = serde_json::Map::new();
    down_params.insert(
      "type".to_string(),
      json!(if send_text.is_some() { "keyDown" } else { "rawKeyDown" }),
    );
    down_params.insert("key".to_string(), json!(spec.key));
    if !spec.code.is_empty() {
      down_params.insert("code".to_string(), json!(spec.code));
    }
    if spec.windows_virtual_key_code != 0 {
      down_params.insert(
        "windowsVirtualKeyCode".to_string(),
        json!(spec.windows_virtual_key_code),
      );
      down_params.insert(
        "nativeVirtualKeyCode".to_string(),
        json!(spec.windows_virtual_key_code),
      );
    }
    if modifiers != 0 {
      down_params.insert("modifiers".to_string(), json!(modifiers));
    }
    if let Some(text) = send_text {
      down_params.insert("text".to_string(), json!(text));
      down_params.insert("unmodifiedText".to_string(), json!(text));
    }

    if let Err(err) = self.call_cdp("Input.dispatchKeyEvent", Value::Object(down_params)) {
      return ToolCallOutcome::ToolError(err.to_string());
    }

    let mut up_params = serde_json::Map::new();
    up_params.insert("type".to_string(), json!("keyUp"));
    up_params.insert("key".to_string(), json!(spec.key));
    if !spec.code.is_empty() {
      up_params.insert("code".to_string(), json!(spec.code));
    }
    if spec.windows_virtual_key_code != 0 {
      up_params.insert(
        "windowsVirtualKeyCode".to_string(),
        json!(spec.windows_virtual_key_code),
      );
      up_params.insert(
        "nativeVirtualKeyCode".to_string(),
        json!(spec.windows_virtual_key_code),
      );
    }
    if modifiers != 0 {
      up_params.insert("modifiers".to_string(), json!(modifiers));
    }

    if let Err(err) = self.call_cdp("Input.dispatchKeyEvent", Value::Object(up_params)) {
      return ToolCallOutcome::ToolError(err.to_string());
    }

    let payload = json!({
      "pressed": true,
      "key": spec.key,
      "code": spec.code,
      "modifiers": modifiers,
      "selector": selector,
    });
    ToolCallOutcome::Success(text_tool_result(payload.to_string()))
  }

  fn window_state(&self) -> ToolCallOutcome {
    let window = self.webview.window();
    let label = self.webview.label().to_string();
    let url = self.webview.url().map(|u| u.to_string()).ok();
    let title = window.title().ok();
    let visible = window.is_visible().ok();
    let scale_factor = window.scale_factor().ok();
    let inner_size = window
      .inner_size()
      .ok()
      .map(|s| json!({ "width": s.width, "height": s.height }));
    let outer_size = window
      .outer_size()
      .ok()
      .map(|s| json!({ "width": s.width, "height": s.height }));
    let inner_position = window
      .inner_position()
      .ok()
      .map(|p| json!({ "x": p.x, "y": p.y }));
    let outer_position = window
      .outer_position()
      .ok()
      .map(|p| json!({ "x": p.x, "y": p.y }));

    let payload = json!({
      "label": label,
      "url": url,
      "title": title,
      "visible": visible,
      "scale_factor": scale_factor,
      "inner_size": inner_size,
      "outer_size": outer_size,
      "inner_position": inner_position,
      "outer_position": outer_position,
    });

    ToolCallOutcome::Success(text_tool_result(
      serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
    ))
  }
}

impl<R> McpBackend for CefMcpBackend<R>
where
  R: Runtime,
  R::WebviewDispatcher: AsCefWebviewDispatcher,
{
  fn call_tool(&self, name: &str, args: Value) -> ToolCallOutcome {
    match name {
      "cef_eval_js" => self.eval_js(&args),
      "cef_dom_snapshot" => self.dom_snapshot(&args),
      "cef_screenshot" => self.screenshot(&args),
      "cef_console_logs" => self.console_logs(&args),
      "cef_network_logs" => self.network_logs(&args),
      "cef_click" => self.click(&args),
      "cef_type_text" => self.type_text(&args),
      "cef_press_key" => self.press_key(&args),
      "cef_window_state" => self.window_state(),
      other => ToolCallOutcome::InvalidParams(format!("unknown tool: {other}")),
    }
  }
}

struct KeySpec {
  key: String,
  code: String,
  windows_virtual_key_code: i64,
  text: Option<String>,
}

fn parse_modifiers(value: Option<&Value>) -> Result<i64, String> {
  let Some(val) = value else {
    return Ok(0);
  };
  if let Some(bits) = val.as_i64() {
    if !(0..=15).contains(&bits) {
      return Err("'modifiers' bitfield must be between 0 and 15".to_string());
    }
    return Ok(bits);
  }
  let Some(arr) = val.as_array() else {
    return Err("'modifiers' must be an integer bitfield or array of modifier names".to_string());
  };
  let mut mask = 0i64;
  for item in arr {
    let Some(name) = item.as_str() else {
      return Err("'modifiers' array items must be strings".to_string());
    };
    match name.trim().to_ascii_lowercase().as_str() {
      "alt" | "option" => mask |= 1,
      "ctrl" | "control" => mask |= 2,
      "meta" | "cmd" | "command" | "super" => mask |= 4,
      "shift" => mask |= 8,
      other => {
        return Err(format!(
          "unknown modifier '{other}'; expected Alt, Ctrl, Meta/Cmd, or Shift"
        ));
      }
    }
  }
  Ok(mask)
}

fn resolve_key_spec(raw: &str) -> KeySpec {
  match raw {
    "Enter" => KeySpec {
      key: "Enter".into(),
      code: "Enter".into(),
      windows_virtual_key_code: 13,
      text: Some("\r".into()),
    },
    "Tab" => KeySpec {
      key: "Tab".into(),
      code: "Tab".into(),
      windows_virtual_key_code: 9,
      text: None,
    },
    "Escape" | "Esc" => KeySpec {
      key: "Escape".into(),
      code: "Escape".into(),
      windows_virtual_key_code: 27,
      text: None,
    },
    "Backspace" => KeySpec {
      key: "Backspace".into(),
      code: "Backspace".into(),
      windows_virtual_key_code: 8,
      text: None,
    },
    "Delete" => KeySpec {
      key: "Delete".into(),
      code: "Delete".into(),
      windows_virtual_key_code: 46,
      text: None,
    },
    "ArrowLeft" => KeySpec {
      key: "ArrowLeft".into(),
      code: "ArrowLeft".into(),
      windows_virtual_key_code: 37,
      text: None,
    },
    "ArrowUp" => KeySpec {
      key: "ArrowUp".into(),
      code: "ArrowUp".into(),
      windows_virtual_key_code: 38,
      text: None,
    },
    "ArrowRight" => KeySpec {
      key: "ArrowRight".into(),
      code: "ArrowRight".into(),
      windows_virtual_key_code: 39,
      text: None,
    },
    "ArrowDown" => KeySpec {
      key: "ArrowDown".into(),
      code: "ArrowDown".into(),
      windows_virtual_key_code: 40,
      text: None,
    },
    "Home" => KeySpec {
      key: "Home".into(),
      code: "Home".into(),
      windows_virtual_key_code: 36,
      text: None,
    },
    "End" => KeySpec {
      key: "End".into(),
      code: "End".into(),
      windows_virtual_key_code: 35,
      text: None,
    },
    "PageUp" => KeySpec {
      key: "PageUp".into(),
      code: "PageUp".into(),
      windows_virtual_key_code: 33,
      text: None,
    },
    "PageDown" => KeySpec {
      key: "PageDown".into(),
      code: "PageDown".into(),
      windows_virtual_key_code: 34,
      text: None,
    },
    "Space" | " " => KeySpec {
      key: " ".into(),
      code: "Space".into(),
      windows_virtual_key_code: 32,
      text: Some(" ".into()),
    },
    other => {
      if let Some(rest) = other.strip_prefix('F').or_else(|| other.strip_prefix('f'))
        && let Ok(num) = rest.parse::<i64>()
        && (1..=12).contains(&num)
      {
        let canonical = format!("F{num}");
        return KeySpec {
          key: canonical.clone(),
          code: canonical,
          windows_virtual_key_code: 111 + num,
          text: None,
        };
      }
      let mut chars = other.chars();
      if let (Some(ch), None) = (chars.next(), chars.next()) {
        let (code, vk) = if ch.is_ascii_alphabetic() {
          let upper = ch.to_ascii_uppercase();
          (format!("Key{upper}"), upper as i64)
        } else if ch.is_ascii_digit() {
          (format!("Digit{ch}"), ch as i64)
        } else {
          match ch {
            '/' | '?' => ("Slash".to_string(), 191),
            '-' | '_' => ("Minus".to_string(), 189),
            '=' | '+' => ("Equal".to_string(), 187),
            '[' | '{' => ("BracketLeft".to_string(), 219),
            ']' | '}' => ("BracketRight".to_string(), 221),
            '\\' | '|' => ("Backslash".to_string(), 220),
            ';' | ':' => ("Semicolon".to_string(), 186),
            '\'' | '"' => ("Quote".to_string(), 222),
            ',' | '<' => ("Comma".to_string(), 188),
            '.' | '>' => ("Period".to_string(), 190),
            '`' | '~' => ("Backquote".to_string(), 192),
            _ => (String::new(), 0),
          }
        };
        return KeySpec {
          key: other.to_string(),
          code,
          windows_virtual_key_code: vk,
          text: Some(other.to_string()),
        };
      }
      KeySpec {
        key: other.to_string(),
        code: String::new(),
        windows_virtual_key_code: 0,
        text: None,
      }
    }
  }
}

fn text_tool_result(text: String) -> Value {
  json!({
    "content": [{
      "type": "text",
      "text": text,
    }],
    "isError": false,
  })
}

fn error_tool_result(text: String) -> Value {
  json!({
    "content": [{
      "type": "text",
      "text": text,
    }],
    "isError": true,
  })
}

fn mcp_tool_definitions() -> Value {
  json!([
    {
      "name": "cef_eval_js",
      "description": "Evaluate a JavaScript expression in the active CEF webview via CDP Runtime.evaluate.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "expression": { "type": "string", "description": "JavaScript expression to evaluate." },
          "await_promise": { "type": "boolean", "description": "Whether to await returned promises (default: true)." },
          "return_by_value": { "type": "boolean", "description": "Whether to serialize the result by value (default: true)." }
        },
        "required": ["expression"]
      }
    },
    {
      "name": "cef_dom_snapshot",
      "description": "Capture a bounded outerHTML snapshot and interactive accessibility summary of the current document or selector.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "selector": { "type": "string", "description": "Optional CSS selector to scope the snapshot." },
          "max_html_chars": { "type": "integer", "minimum": 0, "description": "Maximum outerHTML characters returned (default: 32768)." },
          "include_interactive": { "type": "boolean", "description": "Include interactive element/ARIA summary (default: true)." }
        }
      }
    },
    {
      "name": "cef_screenshot",
      "description": "Capture a screenshot of the CEF webview via CDP Page.captureScreenshot.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "format": { "type": "string", "enum": ["png", "jpeg", "webp"], "description": "Image encoding format (default: png)." },
          "quality": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Compression quality for jpeg/webp (0-100)." },
          "from_surface": { "type": "boolean", "description": "Capture from the surface rather than the view (default: true)." },
          "capture_beyond_viewport": { "type": "boolean", "description": "Capture beyond the viewport (default: false)." },
          "selector": { "type": "string", "description": "Optional CSS selector to crop the screenshot to that element." },
          "clip": {
            "type": "object",
            "description": "Optional viewport clip region { x, y, width, height, scale? }.",
            "properties": {
              "x": { "type": "number" },
              "y": { "type": "number" },
              "width": { "type": "number" },
              "height": { "type": "number" },
              "scale": { "type": "number" }
            },
            "required": ["x", "y", "width", "height"]
          }
        }
      }
    },
    {
      "name": "cef_console_logs",
      "description": "Read captured browser console, log, and uncaught exception entries from the bounded ring buffer.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "level": { "type": "string", "description": "Optional case-insensitive level filter (e.g. log, info, warning, error)." },
          "limit": { "type": "integer", "minimum": 0, "description": "Maximum number of recent entries to return." },
          "clear": { "type": "boolean", "description": "Clear buffered entries after reading (default: false)." }
        }
      }
    },
    {
      "name": "cef_network_logs",
      "description": "Read captured network request, response, and failure events from the bounded ring buffer.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "url_contains": { "type": "string", "description": "Optional substring filter on URL." },
          "method": { "type": "string", "description": "Optional HTTP method filter (e.g. GET, POST)." },
          "kind": { "type": "string", "enum": ["request", "response", "failed"], "description": "Optional event kind filter." },
          "status": { "type": "integer", "description": "Optional HTTP status code filter (e.g. 200, 404, 500)." },
          "resource_type": { "type": "string", "description": "Optional case-insensitive CDP resource type filter (e.g. Fetch, XHR, Document)." },
          "limit": { "type": "integer", "minimum": 0, "description": "Maximum number of recent entries to return." },
          "clear": { "type": "boolean", "description": "Clear buffered entries after reading (default: false)." }
        }
      }
    },
    {
      "name": "cef_click",
      "description": "Dispatch a mouse move, press, and release click at a CSS selector or viewport coordinates via CDP Input.dispatchMouseEvent.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "selector": { "type": "string", "description": "Optional CSS selector to scroll into view and click at its center." },
          "x": { "type": "number", "description": "Viewport X coordinate (required unless 'selector' is provided)." },
          "y": { "type": "number", "description": "Viewport Y coordinate (required unless 'selector' is provided)." },
          "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Mouse button (default: left)." },
          "click_count": { "type": "integer", "minimum": 1, "description": "Number of clicks (default: 1)." },
          "modifiers": { "description": "Modifier key bitfield (Alt=1, Ctrl=2, Meta=4, Shift=8) or array of names (['Meta', 'Shift'])." }
        }
      }
    },
    {
      "name": "cef_type_text",
      "description": "Insert text into the focused element (or an element matched by 'selector') via CDP Input.insertText.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "selector": { "type": "string", "description": "Optional CSS selector to focus/click before inserting text." },
          "text": { "type": "string", "description": "Text to insert." }
        },
        "required": ["text"]
      }
    },
    {
      "name": "cef_press_key",
      "description": "Dispatch a keyboard key press and release (Enter, Escape, Tab, arrows, shortcuts) via CDP Input.dispatchKeyEvent.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "key": { "type": "string", "description": "Key name (e.g. 'Enter', 'Escape', 'Tab', 'Backspace', 'ArrowDown', 'k')." },
          "modifiers": { "description": "Optional modifier bitfield (Alt=1, Ctrl=2, Meta=4, Shift=8) or array of names (e.g. ['Meta', 'Shift'])." },
          "selector": { "type": "string", "description": "Optional CSS selector to focus before dispatching the key." }
        },
        "required": ["key"]
      }
    },
    {
      "name": "cef_window_state",
      "description": "Query the current webview URL and host window title, size, position, and visibility.",
      "inputSchema": {
        "type": "object",
        "properties": {}
      }
    }
  ])
}

fn run_accept_loop(
  listener: TcpListener,
  shutdown: Arc<AtomicBool>,
  auth_token: Option<String>,
  backend: Arc<dyn McpBackend>,
) {
  for incoming in listener.incoming() {
    if shutdown.load(Ordering::Acquire) {
      break;
    }

    let Ok(stream) = incoming else {
      if shutdown.load(Ordering::Acquire) {
        break;
      }
      continue;
    };

    if shutdown.load(Ordering::Acquire) {
      break;
    }

    let conn_token = auth_token.clone();
    let conn_backend = Arc::clone(&backend);
    std::thread::spawn(move || {
      let _ = handle_connection(stream, conn_token.as_deref(), conn_backend.as_ref());
    });
  }
}

struct HttpRequest {
  method: String,
  path: String,
  headers: HashMap<String, String>,
  body: Vec<u8>,
}

enum HttpReadError {
  BadRequest(&'static str),
  PayloadTooLarge,
  Io(std::io::Error),
}

fn handle_connection(
  mut stream: TcpStream,
  expected_token: Option<&str>,
  backend: &dyn McpBackend,
) -> std::io::Result<()> {
  let _ = stream.set_read_timeout(Some(HTTP_SOCKET_TIMEOUT));
  let _ = stream.set_write_timeout(Some(HTTP_SOCKET_TIMEOUT));

  let request = match read_http_request(&mut stream) {
    Ok(req) => req,
    Err(HttpReadError::BadRequest(msg)) => {
      return write_http_response(
        &mut stream,
        400,
        "Bad Request",
        &[],
        "application/json",
        serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default().as_slice(),
      );
    }
    Err(HttpReadError::PayloadTooLarge) => {
      return write_http_response(
        &mut stream,
        413,
        "Payload Too Large",
        &[],
        "application/json",
        br#"{"error":"request body exceeds maximum allowed size"}"#,
      );
    }
    Err(HttpReadError::Io(err)) => return Err(err),
  };

  if !is_loopback_host(request.headers.get("host").map(String::as_str)) {
    return write_http_response(
      &mut stream,
      403,
      "Forbidden",
      &[],
      "application/json",
      br#"{"error":"non-loopback Host header rejected"}"#,
    );
  }

  let path = request
    .path
    .split('?')
    .next()
    .unwrap_or(request.path.as_str());
  if path != "/mcp" {
    return write_http_response(
      &mut stream,
      404,
      "Not Found",
      &[],
      "application/json",
      br#"{"error":"not found"}"#,
    );
  }

  if !request.method.eq_ignore_ascii_case("POST") {
    return write_http_response(
      &mut stream,
      405,
      "Method Not Allowed",
      &[("Allow", "POST")],
      "application/json",
      br#"{"error":"method not allowed"}"#,
    );
  }

  if !validate_bearer_auth(
    expected_token,
    request.headers.get("authorization").map(String::as_str),
  ) {
    return write_http_response(
      &mut stream,
      401,
      "Unauthorized",
      &[("WWW-Authenticate", "Bearer")],
      "application/json",
      br#"{"error":"unauthorized"}"#,
    );
  }

  if let Some(content_type) = request.headers.get("content-type") {
    let media_type = content_type
      .split(';')
      .next()
      .unwrap_or("")
      .trim();
    if !media_type.eq_ignore_ascii_case("application/json") {
      return write_http_response(
        &mut stream,
        415,
        "Unsupported Media Type",
        &[],
        "application/json",
        br#"{"error":"Content-Type must be application/json"}"#,
      );
    }
  }

  match process_json_rpc(&request.body, backend) {
    Some(response_json) => {
      let bytes = serde_json::to_vec(&response_json).unwrap_or_default();
      write_http_response(&mut stream, 200, "OK", &[], "application/json", &bytes)
    }
    None => write_http_response(&mut stream, 202, "Accepted", &[], "application/json", b""),
  }
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, HttpReadError> {
  let mut reader = BufReader::new(stream);
  let mut request_line = String::new();
  let bytes_read = reader
    .read_line(&mut request_line)
    .map_err(HttpReadError::Io)?;
  if bytes_read == 0 {
    return Err(HttpReadError::BadRequest("empty request"));
  }

  let mut parts = request_line.trim_end_matches(['\r', '\n']).split_whitespace();
  let method = parts
    .next()
    .ok_or(HttpReadError::BadRequest("missing HTTP method"))?
    .to_string();
  let path = parts
    .next()
    .ok_or(HttpReadError::BadRequest("missing HTTP request target"))?
    .to_string();
  let version = parts
    .next()
    .ok_or(HttpReadError::BadRequest("missing HTTP version"))?;
  if !version.starts_with("HTTP/1.") || parts.next().is_some() {
    return Err(HttpReadError::BadRequest("unsupported HTTP request line"));
  }

  let mut header_bytes = bytes_read;
  let mut headers = HashMap::new();
  loop {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(HttpReadError::Io)?;
    if n == 0 {
      return Err(HttpReadError::BadRequest("unexpected EOF in headers"));
    }
    header_bytes += n;
    if header_bytes > MAX_HTTP_HEADER_BYTES {
      return Err(HttpReadError::BadRequest("HTTP headers too large"));
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
      break;
    }
    let Some((name, value)) = trimmed.split_once(':') else {
      return Err(HttpReadError::BadRequest("malformed HTTP header"));
    };
    let lower_name = name.trim().to_ascii_lowercase();
    let trimmed_value = value.trim().to_string();
    if lower_name == "content-length"
      && let Some(prev) = headers.get(&lower_name)
      && prev != &trimmed_value
    {
      return Err(HttpReadError::BadRequest("conflicting Content-Length headers"));
    }
    headers.insert(lower_name, trimmed_value);
  }

  let is_chunked = headers
    .get("transfer-encoding")
    .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

  let body = if is_chunked {
    read_chunked_body(&mut reader)?
  } else if let Some(len_str) = headers.get("content-length") {
    let len: usize = len_str
      .parse()
      .map_err(|_| HttpReadError::BadRequest("invalid Content-Length"))?;
    if len > MAX_HTTP_BODY_BYTES {
      return Err(HttpReadError::PayloadTooLarge);
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).map_err(HttpReadError::Io)?;
    buf
  } else {
    Vec::new()
  };

  Ok(HttpRequest {
    method,
    path,
    headers,
    body,
  })
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpReadError> {
  let mut body = Vec::new();
  loop {
    let mut size_line = String::new();
    let n = reader.read_line(&mut size_line).map_err(HttpReadError::Io)?;
    if n == 0 {
      return Err(HttpReadError::BadRequest("unexpected EOF in chunked body"));
    }
    let hex_len = size_line
      .trim_end_matches(['\r', '\n'])
      .split(';')
      .next()
      .unwrap_or("")
      .trim();
    let chunk_len = usize::from_str_radix(hex_len, 16)
      .map_err(|_| HttpReadError::BadRequest("invalid chunk size"))?;
    if chunk_len == 0 {
      loop {
        let mut trailer = String::new();
        let tn = reader.read_line(&mut trailer).map_err(HttpReadError::Io)?;
        if tn == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
          break;
        }
      }
      return Ok(body);
    }
    if body.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
      return Err(HttpReadError::PayloadTooLarge);
    }
    let start = body.len();
    body.resize(start + chunk_len, 0);
    reader
      .read_exact(&mut body[start..])
      .map_err(HttpReadError::Io)?;
    let mut crlf = [0u8; 2];
    reader.read_exact(&mut crlf).map_err(HttpReadError::Io)?;
    if crlf != *b"\r\n" {
      return Err(HttpReadError::BadRequest("malformed chunk terminator"));
    }
  }
}

fn write_http_response(
  stream: &mut TcpStream,
  status: u16,
  reason: &str,
  extra_headers: &[(&str, &str)],
  content_type: &str,
  body: &[u8],
) -> std::io::Result<()> {
  let mut head = format!(
    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
    body.len()
  );
  for (name, value) in extra_headers {
    head.push_str(name);
    head.push_str(": ");
    head.push_str(value);
    head.push_str("\r\n");
  }
  head.push_str("\r\n");
  stream.write_all(head.as_bytes())?;
  if !body.is_empty() {
    stream.write_all(body)?;
  }
  stream.flush()
}

pub(crate) fn is_loopback_host(host_header: Option<&str>) -> bool {
  let Some(raw) = host_header else {
    return true;
  };
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return false;
  }
  let host = if let Some(rest) = trimmed.strip_prefix('[') {
    let Some((inner, after)) = rest.split_once(']') else {
      return false;
    };
    if !after.is_empty() && !after.starts_with(':') {
      return false;
    }
    inner
  } else {
    trimmed.split(':').next().unwrap_or(trimmed)
  };
  host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

pub(crate) fn validate_bearer_auth(expected: Option<&str>, auth_header: Option<&str>) -> bool {
  let Some(expected_token) = expected else {
    return true;
  };
  let Some(header) = auth_header else {
    return false;
  };
  let trimmed = header.trim();
  let Some((scheme, provided)) = trimmed.split_once(char::is_whitespace) else {
    return false;
  };
  if !scheme.eq_ignore_ascii_case("bearer") {
    return false;
  }
  let provided = provided.trim();
  if provided.is_empty() {
    return false;
  }
  constant_time_token_eq(expected_token, provided)
}

fn constant_time_token_eq(expected: &str, provided: &str) -> bool {
  let expected_digest = Sha256::digest(expected.as_bytes());
  let provided_digest = Sha256::digest(provided.as_bytes());
  let mut diff = 0u8;
  for (a, b) in expected_digest.iter().zip(provided_digest.iter()) {
    diff |= a ^ b;
  }
  diff == 0
}

/// Processes a single JSON-RPC 2.0 payload against `backend`.
///
/// Returns `None` for valid JSON-RPC notifications (messages without an `id`).
fn process_json_rpc(body: &[u8], backend: &dyn McpBackend) -> Option<Value> {
  let req: Value = match serde_json::from_slice(body) {
    Ok(val) => val,
    Err(err) => {
      return Some(json_rpc_error(
        Value::Null,
        -32700,
        &format!("Parse error: {err}"),
      ));
    }
  };

  let Some(obj) = req.as_object() else {
    return Some(json_rpc_error(
      Value::Null,
      -32600,
      "Invalid Request: expected JSON object",
    ));
  };

  let id = obj.get("id").cloned();

  if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
    return Some(json_rpc_error(
      id.unwrap_or(Value::Null),
      -32600,
      "Invalid Request: jsonrpc must be \"2.0\"",
    ));
  }

  let Some(method) = obj.get("method").and_then(Value::as_str) else {
    return Some(json_rpc_error(
      id.unwrap_or(Value::Null),
      -32600,
      "Invalid Request: missing string method",
    ));
  };

  // JSON-RPC 2.0 notifications omit `id`.
  let Some(id) = id else {
    return None;
  };

  let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

  match method {
    "initialize" => Some(json_rpc_result(
      id,
      json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {
          "tools": {
            "listChanged": false
          }
        },
        "serverInfo": {
          "name": "tauri-runtime-cef-mcp",
          "version": env!("CARGO_PKG_VERSION")
        }
      }),
    )),
    "ping" => Some(json_rpc_result(id, json!({}))),
    "tools/list" => Some(json_rpc_result(
      id,
      json!({
        "tools": mcp_tool_definitions()
      }),
    )),
    "tools/call" => {
      let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
        return Some(json_rpc_error(
          id,
          -32602,
          "Invalid params: missing tool 'name'",
        ));
      };
      let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
      if !arguments.is_object() {
        return Some(json_rpc_error(
          id,
          -32602,
          "Invalid params: 'arguments' must be an object",
        ));
      }

      match backend.call_tool(tool_name, arguments) {
        ToolCallOutcome::Success(result) => Some(json_rpc_result(id, result)),
        ToolCallOutcome::ToolError(msg) => Some(json_rpc_result(id, error_tool_result(msg))),
        ToolCallOutcome::InvalidParams(msg) => Some(json_rpc_error(id, -32602, &msg)),
      }
    }
    other => Some(json_rpc_error(
      id,
      -32601,
      &format!("Method not found: {other}"),
    )),
  }
}

fn json_rpc_result(id: Value, result: Value) -> Value {
  json!({
    "jsonrpc": "2.0",
    "id": id,
    "result": result,
  })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
  json!({
    "jsonrpc": "2.0",
    "id": id,
    "error": {
      "code": code,
      "message": message,
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  struct MockBackend;

  impl McpBackend for MockBackend {
    fn call_tool(&self, name: &str, args: Value) -> ToolCallOutcome {
      match name {
        "cef_eval_js" => ToolCallOutcome::Success(text_tool_result(
          json!({ "echo_expr": args.get("expression") }).to_string(),
        )),
        "cef_window_state" => ToolCallOutcome::Success(text_tool_result(
          json!({ "title": "Mock Window" }).to_string(),
        )),
        other => ToolCallOutcome::InvalidParams(format!("unknown tool: {other}")),
      }
    }
  }

  #[test]
  fn config_security_gating_rejects_disabled_and_unsecured_release_builds() {
    let default_cfg = McpBridgeConfig::default();
    assert!(!default_cfg.enabled);
    assert!(!default_cfg.allow_in_release);
    assert_eq!(default_cfg.port, 0);
    assert!(matches!(
      default_cfg.validate_for_build(true),
      Err(McpBridgeError::Disabled)
    ));
    assert!(matches!(
      default_cfg.validate_for_build(false),
      Err(McpBridgeError::Disabled)
    ));

    let empty_token_cfg = McpBridgeConfig::new().enabled(true).auth_token("   ");
    assert!(matches!(
      empty_token_cfg.validate_for_build(true),
      Err(McpBridgeError::EmptyAuthToken)
    ));

    let debug_cfg = McpBridgeConfig::new().enabled(true);
    assert!(debug_cfg.validate_for_build(true).is_ok());
    assert!(matches!(
      debug_cfg.validate_for_build(false),
      Err(McpBridgeError::ReleaseModeNotAllowed)
    ));

    let release_no_token = McpBridgeConfig::new()
      .enabled(true)
      .allow_in_release(true);
    assert!(matches!(
      release_no_token.validate_for_build(false),
      Err(McpBridgeError::ReleaseModeRequiresAuthToken)
    ));

    let release_secured = McpBridgeConfig::new()
      .enabled(true)
      .allow_in_release(true)
      .auth_token("super-secret-token");
    assert!(release_secured.validate_for_build(false).is_ok());
  }

  #[test]
  fn bearer_token_validation_and_host_checks() {
    assert!(validate_bearer_auth(None, None));
    assert!(validate_bearer_auth(None, Some("Bearer anything")));

    assert!(!validate_bearer_auth(Some("secret-123"), None));
    assert!(!validate_bearer_auth(
      Some("secret-123"),
      Some("Basic c2VjcmV0")
    ));
    assert!(!validate_bearer_auth(Some("secret-123"), Some("Bearer ")));
    assert!(!validate_bearer_auth(
      Some("secret-123"),
      Some("Bearer wrong-token")
    ));
    assert!(!validate_bearer_auth(
      Some("secret-123"),
      Some("Bearer secret-1234")
    ));
    assert!(validate_bearer_auth(
      Some("secret-123"),
      Some("Bearer secret-123")
    ));
    assert!(validate_bearer_auth(
      Some("secret-123"),
      Some("bearer secret-123")
    ));

    assert!(is_loopback_host(Some("127.0.0.1:9222")));
    assert!(is_loopback_host(Some("localhost:9222")));
    assert!(is_loopback_host(Some("[::1]:9222")));
    assert!(!is_loopback_host(Some("evil.example.com:9222")));
    assert!(!is_loopback_host(Some("0.0.0.0:9222")));
  }

  #[test]
  fn json_rpc_initialize_and_tools_list_formatting() {
    let init_req = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
    let init_resp = process_json_rpc(init_req, &MockBackend).expect("initialize returns response");
    assert_eq!(init_resp["jsonrpc"], "2.0");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(
      init_resp["result"]["serverInfo"]["name"],
      "tauri-runtime-cef-mcp"
    );
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());

    let list_req = br#"{"jsonrpc":"2.0","id":"req-2","method":"tools/list"}"#;
    let list_resp = process_json_rpc(list_req, &MockBackend).expect("tools/list returns response");
    assert_eq!(list_resp["jsonrpc"], "2.0");
    assert_eq!(list_resp["id"], "req-2");
    let tools = list_resp["result"]["tools"]
      .as_array()
      .expect("tools array");
    let names: Vec<&str> = tools
      .iter()
      .filter_map(|t| t.get("name").and_then(Value::as_str))
      .collect();
    assert_eq!(
      names,
      vec![
        "cef_eval_js",
        "cef_dom_snapshot",
        "cef_screenshot",
        "cef_console_logs",
        "cef_network_logs",
        "cef_click",
        "cef_type_text",
        "cef_press_key",
        "cef_window_state",
      ]
    );
    for tool in tools {
      assert!(tool.get("description").and_then(Value::as_str).is_some());
      assert_eq!(tool["inputSchema"]["type"], "object");
    }

    let notification = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert!(process_json_rpc(notification, &MockBackend).is_none());

    let unknown_method = br#"{"jsonrpc":"2.0","id":9,"method":"does/not/exist"}"#;
    let err_resp = process_json_rpc(unknown_method, &MockBackend).unwrap();
    assert_eq!(err_resp["error"]["code"], -32601);
  }

  #[test]
  fn console_and_network_ring_buffers_are_bounded() {
    let state = CdpBridgeState::new(3, 2);

    for i in 1..=5 {
      let params = serde_json::to_vec(&json!({
        "type": if i % 2 == 0 { "error" } else { "log" },
        "timestamp": i as f64,
        "args": [{ "type": "string", "value": format!("msg-{i}") }],
      }))
      .unwrap();
      state.handle_protocol(DevToolsProtocol::Event {
        method: "Runtime.consoleAPICalled".to_string(),
        params,
      });
    }

    let log_added = serde_json::to_vec(&json!({
      "entry": {
        "source": "security",
        "level": "warning",
        "text": "mixed content",
        "timestamp": 6.0,
        "url": "https://example.test",
        "lineNumber": 42
      }
    }))
    .unwrap();
    state.handle_protocol(DevToolsProtocol::Event {
      method: "Log.entryAdded".to_string(),
      params: log_added,
    });

    {
      let console = state.console_logs.lock().unwrap();
      assert_eq!(console.len(), 3);
      assert_eq!(console.dropped_count(), 3);
      let texts: Vec<String> = console.snapshot().into_iter().map(|e| e.text).collect();
      assert_eq!(texts, vec!["msg-4", "msg-5", "mixed content"]);
    }

    for i in 1..=3 {
      let req_params = serde_json::to_vec(&json!({
        "requestId": format!("r-{i}"),
        "timestamp": i as f64,
        "type": "Fetch",
        "request": {
          "url": format!("https://example.test/api/{i}"),
          "method": "GET"
        }
      }))
      .unwrap();
      state.handle_protocol(DevToolsProtocol::Event {
        method: "Network.requestWillBeSent".to_string(),
        params: req_params,
      });
    }

    let resp_params = serde_json::to_vec(&json!({
      "requestId": "r-3",
      "timestamp": 4.0,
      "type": "Fetch",
      "response": {
        "url": "https://example.test/api/3",
        "status": 200,
        "statusText": "OK",
        "mimeType": "application/json"
      }
    }))
    .unwrap();
    state.handle_protocol(DevToolsProtocol::Event {
      method: "Network.responseReceived".to_string(),
      params: resp_params,
    });

    {
      let network = state.network_logs.lock().unwrap();
      assert_eq!(network.len(), 2);
      assert_eq!(network.dropped_count(), 2);
      let snapshot = network.snapshot();
      assert_eq!(snapshot[0].kind, "request");
      assert_eq!(snapshot[0].request_id, "r-3");
      assert_eq!(snapshot[1].kind, "response");
      assert_eq!(snapshot[1].status, Some(200));
      assert_eq!(snapshot[1].method.as_deref(), Some("GET"));
    }
  }

  #[test]
  fn exception_thrown_and_network_failure_correlation() {
    let state = CdpBridgeState::new(10, 10);

    let exception_params = serde_json::to_vec(&json!({
      "timestamp": 10.0,
      "exceptionDetails": {
        "text": "Uncaught",
        "url": "http://localhost:5173/app.js",
        "lineNumber": 12,
        "exception": {
          "type": "object",
          "subtype": "error",
          "description": "TypeError: cannot read property 'foo' of undefined"
        }
      }
    }))
    .unwrap();
    state.handle_protocol(DevToolsProtocol::Event {
      method: "Runtime.exceptionThrown".to_string(),
      params: exception_params,
    });

    let console_entries = state.console_logs.lock().unwrap().snapshot();
    assert_eq!(console_entries.len(), 1);
    assert_eq!(console_entries[0].source, "exception");
    assert_eq!(console_entries[0].level, "error");
    assert!(console_entries[0].text.contains("TypeError: cannot read property 'foo'"));
    assert_eq!(console_entries[0].line_number, Some(12));

    let req_params = serde_json::to_vec(&json!({
      "requestId": "req-fail",
      "timestamp": 20.0,
      "type": "Fetch",
      "request": {
        "url": "https://api.example.test/submit",
        "method": "POST"
      }
    }))
    .unwrap();
    state.handle_protocol(DevToolsProtocol::Event {
      method: "Network.requestWillBeSent".to_string(),
      params: req_params,
    });

    let fail_params = serde_json::to_vec(&json!({
      "requestId": "req-fail",
      "timestamp": 21.0,
      "type": "Fetch",
      "errorText": "net::ERR_CONNECTION_REFUSED"
    }))
    .unwrap();
    state.handle_protocol(DevToolsProtocol::Event {
      method: "Network.loadingFailed".to_string(),
      params: fail_params,
    });

    let net_entries = state.network_logs.lock().unwrap().snapshot();
    assert_eq!(net_entries.len(), 2);
    assert_eq!(net_entries[1].kind, "failed");
    assert_eq!(net_entries[1].url, "https://api.example.test/submit");
    assert_eq!(net_entries[1].method.as_deref(), Some("POST"));
    assert_eq!(
      net_entries[1].error_text.as_deref(),
      Some("net::ERR_CONNECTION_REFUSED")
    );
  }

  #[test]
  fn key_spec_and_modifiers_parsing() {
    assert_eq!(parse_modifiers(None).unwrap(), 0);
    assert_eq!(parse_modifiers(Some(&json!(6))).unwrap(), 6);
    assert_eq!(
      parse_modifiers(Some(&json!(["Meta", "Shift"]))).unwrap(),
      12
    );
    assert_eq!(
      parse_modifiers(Some(&json!(["ctrl", "alt"]))).unwrap(),
      3
    );
    assert!(parse_modifiers(Some(&json!(["bogus"]))).is_err());
    assert!(parse_modifiers(Some(&json!(-1))).is_err());
    assert!(parse_modifiers(Some(&json!(16))).is_err());

    let enter = resolve_key_spec("Enter");
    assert_eq!(enter.key, "Enter");
    assert_eq!(enter.windows_virtual_key_code, 13);
    assert_eq!(enter.text.as_deref(), Some("\r"));

    let k = resolve_key_spec("k");
    assert_eq!(k.key, "k");
    assert_eq!(k.code, "KeyK");
    assert_eq!(k.windows_virtual_key_code, 75);

    let slash = resolve_key_spec("/");
    assert_eq!(slash.code, "Slash");
    assert_eq!(slash.windows_virtual_key_code, 191);

    let f5 = resolve_key_spec("f5");
    assert_eq!(f5.key, "F5");
    assert_eq!(f5.windows_virtual_key_code, 116);

    let esc = resolve_key_spec("Escape");
    assert_eq!(esc.windows_virtual_key_code, 27);
    assert!(esc.text.is_none());
  }

  #[test]
  fn method_result_correlation_matches_allocated_id() {
    let state = CdpBridgeState::new(10, 10);
    let id1 = allocate_devtools_message_id().unwrap();
    let id2 = allocate_devtools_message_id().unwrap();
    assert_ne!(id1, id2);

    let rx1 = state.register_pending(id1);
    let rx2 = state.register_pending(id2);

    state.handle_protocol(DevToolsProtocol::MethodResult {
      message_id: id2,
      success: true,
      result: br#"{"value":2}"#.to_vec(),
    });
    state.handle_protocol(DevToolsProtocol::MethodResult {
      message_id: id1,
      success: false,
      result: br#"{"message":"boom"}"#.to_vec(),
    });

    let res2 = rx2.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(res2.success);
    assert_eq!(res2.result, br#"{"value":2}"#);

    let res1 = rx1.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(!res1.success);
    assert_eq!(res1.result, br#"{"message":"boom"}"#);
  }

  #[test]
  fn http_server_enforces_bearer_auth_and_serves_mcp_loopback() {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let backend: Arc<dyn McpBackend> = Arc::new(MockBackend);
    let handle = McpBridgeHandle {
      addr,
      auth_token: Some("tok-abc".to_string()),
      shutdown: Arc::clone(&shutdown),
      thread: Some(
        std::thread::spawn(move || {
          run_accept_loop(
            listener,
            shutdown,
            Some("tok-abc".to_string()),
            backend,
          );
        }),
      ),
      session_file: None,
    };

    // Unauthenticated request must fail with 401.
    let mut unauth_stream = TcpStream::connect(handle.addr()).unwrap();
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
    write!(
      unauth_stream,
      "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
      body.len()
    )
    .unwrap();
    unauth_stream.write_all(body).unwrap();
    let mut unauth_resp = String::new();
    unauth_stream.read_to_string(&mut unauth_resp).unwrap();
    assert!(unauth_resp.starts_with("HTTP/1.1 401 Unauthorized"));

    // Authenticated request must succeed with 200 and JSON-RPC result.
    let mut auth_stream = TcpStream::connect(handle.addr()).unwrap();
    write!(
      auth_stream,
      "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
      body.len()
    )
    .unwrap();
    auth_stream.write_all(body).unwrap();
    let mut auth_resp = String::new();
    auth_stream.read_to_string(&mut auth_resp).unwrap();
    assert!(auth_resp.starts_with("HTTP/1.1 200 OK"));
    let (_, json_body) = auth_resp.split_once("\r\n\r\n").unwrap();
    let parsed: Value = serde_json::from_str(json_body).unwrap();
    assert_eq!(parsed["id"], 1);
    assert_eq!(parsed["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
  }

  #[test]
  fn session_discovery_path_sanitizes_and_falls_back_on_empty_label() {
    let dir = std::env::temp_dir().join(format!(
      "ctauri-mcp-session-label-test-{}",
      std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    assert_eq!(
      resolve_session_discovery_path(&dir, 1234, "main", 41000),
      dir.join("1234-main.json")
    );
    assert_eq!(
      resolve_session_discovery_path(&dir, 1234, "", 41001),
      dir.join("1234-webview.json")
    );
    assert_eq!(
      resolve_session_discovery_path(&dir, 1234, "tab/1:hello world", 41002),
      dir.join("1234-tab_1_hello_world.json")
    );

    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn session_discovery_path_avoids_collision_with_port_suffix() {
    let dir = std::env::temp_dir().join(format!(
      "ctauri-mcp-session-collision-test-{}",
      std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let first = resolve_session_discovery_path(&dir, 5678, "main", 42001);
    assert_eq!(first, dir.join("5678-main.json"));
    std::fs::write(&first, b"{}").unwrap();

    let second = resolve_session_discovery_path(&dir, 5678, "main", 42002);
    assert_eq!(second, dir.join("5678-main-42002.json"));

    let empty_first = resolve_session_discovery_path(&dir, 5678, "", 42003);
    assert_eq!(empty_first, dir.join("5678-webview.json"));
    std::fs::write(&empty_first, b"{}").unwrap();

    let empty_second = resolve_session_discovery_path(&dir, 5678, "", 42004);
    assert_eq!(empty_second, dir.join("5678-webview-42004.json"));

    let _ = std::fs::remove_dir_all(&dir);
  }
}
