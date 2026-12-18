// Copyright 2019-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Environment diagnostics (`ctauri_doctor`) and macOS `.app` CEF bundle inspection
//! (`ctauri_inspect_bundle`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

const CEF_FRAMEWORK_NAME: &str = "Chromium Embedded Framework.framework";
const HELPER_SUFFIXES: &[&str] = &["", " (GPU)", " (Renderer)", " (Plugin)", " (Alerts)"];

/// Status of a single toolchain executable checked by `ctauri_doctor`.
#[derive(Debug, Clone, Serialize)]
pub struct ToolCheck {
  pub name: &'static str,
  pub available: bool,
  pub applicable: bool,
  pub version_or_detail: Option<String>,
}

/// Candidate CEF binary distribution discovered on the machine.
#[derive(Debug, Clone, Serialize)]
pub struct CefPathCandidate {
  pub source: String,
  pub path: String,
  pub valid: bool,
}

/// Full environment report returned by `ctauri_doctor`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
  pub os: &'static str,
  pub arch: &'static str,
  pub workspace_dir: Option<String>,
  pub tools: Vec<ToolCheck>,
  pub env_cef_path: Option<String>,
  pub default_cache_cef_path: Option<String>,
  pub cef_candidates: Vec<CefPathCandidate>,
  pub recommended_cef_path: Option<String>,
  pub ready: bool,
}

/// Status of one of the 5 CEF helper `.app` bundles.
#[derive(Debug, Clone, Serialize)]
pub struct HelperBundleStatus {
  pub name: String,
  pub present: bool,
  pub info_plist_present: bool,
  pub binary_present: bool,
}

/// Result of running `plutil -lint` on a single `Info.plist`.
#[derive(Debug, Clone, Serialize)]
pub struct PlistLintResult {
  pub path: String,
  pub passed: Option<bool>,
  pub detail: String,
}

/// Result of running `codesign --verify --deep --strict` on the `.app` bundle.
#[derive(Debug, Clone, Serialize)]
pub struct CodesignStatus {
  pub checked: bool,
  pub signed: Option<bool>,
  pub valid: Option<bool>,
  pub detail: String,
}

/// Full inspection report returned by `ctauri_inspect_bundle`.
#[derive(Debug, Clone, Serialize)]
pub struct BundleInspectionReport {
  pub bundle_path: String,
  pub valid: bool,
  pub main_binary_name: Option<String>,
  pub info_plist_present: bool,
  pub main_binary_present: bool,
  pub cef_framework_present: bool,
  pub cef_framework_binary_present: bool,
  pub helpers: Vec<HelperBundleStatus>,
  pub plist_lints: Vec<PlistLintResult>,
  pub codesign: CodesignStatus,
  pub issues: Vec<String>,
}

/// Checks local build tooling and discovers ready-to-use `CEF_PATH` distributions.
pub fn run_doctor(workspace_dir: Option<&Path>) -> DoctorReport {
  let env_cef = std::env::var_os("CEF_PATH").map(PathBuf::from);
  let cache_cef = dirs::cache_dir().map(|c| c.join("tauri-cef"));
  run_doctor_with_paths(workspace_dir, env_cef.as_deref(), cache_cef.as_deref())
}

pub(crate) fn run_doctor_with_paths(
  workspace_dir: Option<&Path>,
  env_cef_path: Option<&Path>,
  default_cache_path: Option<&Path>,
) -> DoctorReport {
  let tools = vec![
    check_command_version("rustc", "rustc", &["--version"]),
    check_command_version("cargo-tauri", "cargo", &["tauri", "--version"]),
    check_command_version("cmake", "cmake", &["--version"]),
    check_command_version("ninja", "ninja", &["--version"]),
    check_cargo_nextest(),
    check_command_version("pnpm", "pnpm", &["--version"]),
    check_macos_tool("plutil", "/usr/bin/plutil", &["-help"]),
    check_macos_tool("codesign", "/usr/bin/codesign", &["-h"]),
    if cfg!(target_os = "macos") {
      check_command_version("xcode-select", "/usr/bin/xcode-select", &["-p"])
    } else {
      check_macos_tool("xcode-select", "/usr/bin/xcode-select", &["-p"])
    },
  ];

  let mut cef_candidates = Vec::new();
  if let Some(env_path) = env_cef_path {
    collect_cef_candidates("CEF_PATH", env_path, &mut cef_candidates);
  }
  if let Some(cache_path) = default_cache_path {
    collect_cef_candidates("default_cache", cache_path, &mut cef_candidates);
  }
  if let Some(ws) = workspace_dir {
    collect_target_cef_candidates(ws, &mut cef_candidates);
  }

  let recommended_cef_path = cef_candidates
    .iter()
    .find(|c| c.valid)
    .map(|c| c.path.clone());

  let tools_ok = tools
    .iter()
    .filter(|t| t.applicable && matches!(t.name, "cmake" | "ninja" | "cargo-nextest"))
    .all(|t| t.available);
  let ready = tools_ok && recommended_cef_path.is_some();

  DoctorReport {
    os: std::env::consts::OS,
    arch: std::env::consts::ARCH,
    workspace_dir: workspace_dir.map(|p| p.display().to_string()),
    tools,
    env_cef_path: env_cef_path.map(|p| p.display().to_string()),
    default_cache_cef_path: default_cache_path.map(|p| p.display().to_string()),
    cef_candidates,
    recommended_cef_path,
    ready,
  }
}

fn check_command_version(name: &'static str, bin: &str, args: &[&str]) -> ToolCheck {
  match Command::new(bin).args(args).output() {
    Ok(output) if output.status.success() => {
      let line = first_non_empty_line(&output.stdout)
        .or_else(|| first_non_empty_line(&output.stderr))
        .unwrap_or_else(|| "available".to_string());
      ToolCheck {
        name,
        available: true,
        applicable: true,
        version_or_detail: Some(line),
      }
    }
    Ok(output) => ToolCheck {
      name,
      available: false,
      applicable: true,
      version_or_detail: Some(format!("exited with status {}", output.status)),
    },
    Err(err) => ToolCheck {
      name,
      available: false,
      applicable: true,
      version_or_detail: Some(err.to_string()),
    },
  }
}

fn check_cargo_nextest() -> ToolCheck {
  match Command::new("cargo").args(["nextest", "--version"]).output() {
    Ok(output) if output.status.success() => ToolCheck {
      name: "cargo-nextest",
      available: true,
      applicable: true,
      version_or_detail: first_non_empty_line(&output.stdout),
    },
    _ => check_command_version("cargo-nextest", "cargo-nextest", &["--version"]),
  }
}

fn check_macos_tool(name: &'static str, abs_path: &str, probe_args: &[&str]) -> ToolCheck {
  if cfg!(target_os = "macos") {
    let path = Path::new(abs_path);
    if path.exists() {
      let detail = match Command::new(path).args(probe_args).output() {
        Ok(out) => first_non_empty_line(&out.stdout)
          .or_else(|| first_non_empty_line(&out.stderr))
          .unwrap_or_else(|| abs_path.to_string()),
        Err(_) => abs_path.to_string(),
      };
      ToolCheck {
        name,
        available: true,
        applicable: true,
        version_or_detail: Some(format!("{abs_path} ({detail})")),
      }
    } else {
      check_command_version(name, name, probe_args)
    }
  } else {
    ToolCheck {
      name,
      available: false,
      applicable: false,
      version_or_detail: Some("macOS-only tool".to_string()),
    }
  }
}

fn first_non_empty_line(bytes: &[u8]) -> Option<String> {
  String::from_utf8_lossy(bytes)
    .lines()
    .map(str::trim)
    .find(|line| !line.is_empty())
    .map(ToOwned::to_owned)
}

fn cef_marker_name() -> &'static str {
  if cfg!(target_os = "macos") {
    CEF_FRAMEWORK_NAME
  } else if cfg!(target_os = "windows") {
    "libcef.dll"
  } else {
    "libcef.so"
  }
}

fn is_valid_cef_dir(dir: &Path) -> bool {
  dir.join(cef_marker_name()).exists()
}

fn collect_cef_candidates(source: &str, base: &Path, out: &mut Vec<CefPathCandidate>) {
  if !base.exists() {
    return;
  }

  if is_valid_cef_dir(base) {
    out.push(CefPathCandidate {
      source: source.to_string(),
      path: base.display().to_string(),
      valid: true,
    });
    return;
  }

  // `cargo-tauri` caches downloads under `<cef_path>/<version>/<os-arch>`.
  if let Ok(versions) = fs::read_dir(base) {
    for ver_entry in versions.flatten() {
      let ver_path = ver_entry.path();
      if !ver_path.is_dir() {
        continue;
      }
      if is_valid_cef_dir(&ver_path) {
        out.push(CefPathCandidate {
          source: source.to_string(),
          path: ver_path.display().to_string(),
          valid: true,
        });
        continue;
      }
      if let Ok(arches) = fs::read_dir(&ver_path) {
        for arch_entry in arches.flatten() {
          let arch_path = arch_entry.path();
          if arch_path.is_dir() && is_valid_cef_dir(&arch_path) {
            out.push(CefPathCandidate {
              source: source.to_string(),
              path: arch_path.display().to_string(),
              valid: true,
            });
          }
        }
      }
    }
  }
}

fn collect_target_cef_candidates(workspace_dir: &Path, out: &mut Vec<CefPathCandidate>) {
  let preferred_prefixes: &[&str] = if cfg!(target_os = "macos") {
    &["cef_macos_aarch64", "cef_macos_x86_64"]
  } else if cfg!(target_os = "windows") {
    &["cef_windows_x86_64", "cef_windows_aarch64"]
  } else {
    &["cef_"]
  };

  for profile in ["debug", "release"] {
    let build_dir = workspace_dir.join("target").join(profile).join("build");
    let Ok(entries) = fs::read_dir(&build_dir) else {
      continue;
    };
    for entry in entries.flatten() {
      let name = entry.file_name();
      let Some(name_str) = name.to_str() else {
        continue;
      };
      if !name_str.starts_with("cef-dll-sys-") {
        continue;
      }
      let out_dir = entry.path().join("out");
      let Ok(sub_entries) = fs::read_dir(&out_dir) else {
        continue;
      };
      for sub in sub_entries.flatten() {
        let sub_path = sub.path();
        if !sub_path.is_dir() {
          continue;
        }
        let sub_name = sub.file_name();
        let Some(sub_str) = sub_name.to_str() else {
          continue;
        };
        if preferred_prefixes.iter().any(|p| sub_str.starts_with(p)) {
          let valid = is_valid_cef_dir(&sub_path);
          out.push(CefPathCandidate {
            source: format!("target/{profile}/build"),
            path: sub_path.display().to_string(),
            valid,
          });
        }
      }
    }
  }
}

/// Inspects a macOS `.app` bundle for CEF framework, all 5 helper apps, Info.plist lint, and codesign status.
pub fn inspect_bundle(bundle_path: &Path) -> BundleInspectionReport {
  let mut issues = Vec::new();
  let app_root = normalize_app_bundle_root(bundle_path);
  let contents_dir = app_root.join("Contents");

  if !app_root.is_dir() || !contents_dir.is_dir() {
    issues.push(format!(
      "Bundle directory missing Contents/: {}",
      app_root.display()
    ));
    return BundleInspectionReport {
      bundle_path: app_root.display().to_string(),
      valid: false,
      main_binary_name: None,
      info_plist_present: false,
      main_binary_present: false,
      cef_framework_present: false,
      cef_framework_binary_present: false,
      helpers: Vec::new(),
      plist_lints: Vec::new(),
      codesign: CodesignStatus {
        checked: false,
        signed: None,
        valid: None,
        detail: "Bundle Contents/ directory not found".to_string(),
      },
      issues,
    };
  }

  let info_plist_path = contents_dir.join("Info.plist");
  let info_plist_present = info_plist_path.is_file();
  if !info_plist_present {
    issues.push(format!("Missing {}", info_plist_path.display()));
  }

  let macos_dir = contents_dir.join("MacOS");
  let main_binary_name = resolve_main_binary_name(&info_plist_path, &macos_dir);
  let main_binary_present = main_binary_name
    .as_ref()
    .is_some_and(|name| macos_dir.join(name).is_file());
  if !main_binary_present {
    issues.push(format!(
      "Missing main binary in {}",
      macos_dir.display()
    ));
  }

  let frameworks_dir = contents_dir.join("Frameworks");
  let framework_dir = frameworks_dir.join(CEF_FRAMEWORK_NAME);
  let cef_framework_present = framework_dir.is_dir();
  if !cef_framework_present {
    issues.push(format!("Missing {}", framework_dir.display()));
  }
  let cef_framework_binary = framework_dir.join("Chromium Embedded Framework");
  let cef_framework_binary_present = cef_framework_present && cef_framework_binary.is_file();
  if cef_framework_present && !cef_framework_binary_present {
    issues.push(format!(
      "Missing CEF framework binary: {}",
      cef_framework_binary.display()
    ));
  }

  let mut plist_paths_to_lint = Vec::new();
  if info_plist_present {
    plist_paths_to_lint.push(info_plist_path);
  }

  let mut helpers = Vec::new();
  if let Some(bin_name) = &main_binary_name {
    for suffix in HELPER_SUFFIXES {
      let helper_bin = format!("{bin_name} Helper{suffix}");
      let helper_name = format!("{helper_bin}.app");
      let helper_dir = frameworks_dir.join(&helper_name);
      let present = helper_dir.is_dir();
      let helper_contents = helper_dir.join("Contents");
      let helper_plist = helper_contents.join("Info.plist");
      let info_plist_ok = helper_plist.is_file();
      let helper_exec = helper_contents.join("MacOS").join(&helper_bin);
      let binary_present = present && helper_exec.is_file();
      if !present {
        issues.push(format!("Missing CEF helper bundle: {}", helper_dir.display()));
      } else {
        if !info_plist_ok {
          issues.push(format!(
            "Missing Info.plist in helper bundle: {}",
            helper_plist.display()
          ));
        } else {
          plist_paths_to_lint.push(helper_plist);
        }
        if !binary_present {
          issues.push(format!(
            "Missing executable in helper bundle: {}",
            helper_exec.display()
          ));
        }
      }
      helpers.push(HelperBundleStatus {
        name: helper_name,
        present,
        info_plist_present: info_plist_ok,
        binary_present,
      });
    }
  } else {
    issues.push("Cannot check CEF Helper*.app bundles without a resolved main binary name".to_string());
  }

  let mut plist_lints = Vec::new();
  for plist_path in &plist_paths_to_lint {
    let lint = lint_plist(plist_path);
    if lint.passed == Some(false) {
      issues.push(format!("plutil -lint failed on {}: {}", lint.path, lint.detail));
    }
    plist_lints.push(lint);
  }

  let codesign = verify_codesign(&app_root);
  if codesign.valid == Some(false) {
    issues.push(format!("codesign verification failed: {}", codesign.detail));
  }

  let valid = info_plist_present
    && main_binary_present
    && cef_framework_present
    && cef_framework_binary_present
    && helpers.len() == HELPER_SUFFIXES.len()
    && helpers
      .iter()
      .all(|h| h.present && h.info_plist_present && h.binary_present)
    && plist_lints.iter().all(|p| p.passed != Some(false))
    && codesign.valid != Some(false)
    && issues.is_empty();

  BundleInspectionReport {
    bundle_path: app_root.display().to_string(),
    valid,
    main_binary_name,
    info_plist_present,
    main_binary_present,
    cef_framework_present,
    cef_framework_binary_present,
    helpers,
    plist_lints,
    codesign,
    issues,
  }
}

fn normalize_app_bundle_root(path: &Path) -> PathBuf {
  if path.file_name().and_then(|n| n.to_str()) == Some("Contents") {
    if let Some(parent) = path.parent() {
      return parent.to_path_buf();
    }
  }
  path.to_path_buf()
}

fn resolve_main_binary_name(info_plist: &Path, macos_dir: &Path) -> Option<String> {
  if let Ok(xml) = fs::read_to_string(info_plist) {
    if let Some(exe) = extract_plist_string_key(&xml, "CFBundleExecutable") {
      return Some(exe);
    }
  }

  if let Ok(entries) = fs::read_dir(macos_dir) {
    let mut files: Vec<String> = entries
      .flatten()
      .filter(|e| e.path().is_file())
      .filter_map(|e| e.file_name().into_string().ok())
      .collect();
    files.sort();
    if let Some(first) = files.into_iter().next() {
      return Some(first);
    }
  }

  None
}

fn extract_plist_string_key(xml: &str, key: &str) -> Option<String> {
  let needle = format!("<key>{key}</key>");
  let idx = xml.find(&needle)?;
  let rest = &xml[idx + needle.len()..];
  let start_tag = "<string>";
  let end_tag = "</string>";
  let start = rest.find(start_tag)? + start_tag.len();
  let after_start = &rest[start..];
  let end = after_start.find(end_tag)?;
  let value = after_start[..end].trim();
  if value.is_empty() {
    None
  } else {
    Some(value.to_string())
  }
}

fn lint_plist(path: &Path) -> PlistLintResult {
  #[cfg(target_os = "macos")]
  {
    match Command::new("/usr/bin/plutil")
      .args(["-lint"])
      .arg(path)
      .output()
    {
      Ok(output) if output.status.success() => PlistLintResult {
        path: path.display().to_string(),
        passed: Some(true),
        detail: first_non_empty_line(&output.stdout).unwrap_or_else(|| "OK".to_string()),
      },
      Ok(output) => PlistLintResult {
        path: path.display().to_string(),
        passed: Some(false),
        detail: first_non_empty_line(&output.stderr)
          .or_else(|| first_non_empty_line(&output.stdout))
          .unwrap_or_else(|| format!("exited with status {}", output.status)),
      },
      Err(err) => PlistLintResult {
        path: path.display().to_string(),
        passed: Some(false),
        detail: format!("failed to execute plutil: {err}"),
      },
    }
  }
  #[cfg(not(target_os = "macos"))]
  {
    PlistLintResult {
      path: path.display().to_string(),
      passed: None,
      detail: "plutil lint skipped (not running on macOS)".to_string(),
    }
  }
}

fn verify_codesign(app_root: &Path) -> CodesignStatus {
  #[cfg(target_os = "macos")]
  {
    match Command::new("/usr/bin/codesign")
      .args(["--verify", "--deep", "--strict"])
      .arg(app_root)
      .output()
    {
      Ok(output) if output.status.success() => CodesignStatus {
        checked: true,
        signed: Some(true),
        valid: Some(true),
        detail: first_non_empty_line(&output.stderr)
          .or_else(|| first_non_empty_line(&output.stdout))
          .unwrap_or_else(|| "valid on disk".to_string()),
      },
      Ok(output) => {
        let detail = first_non_empty_line(&output.stderr)
          .or_else(|| first_non_empty_line(&output.stdout))
          .unwrap_or_else(|| format!("codesign exited with status {}", output.status));
        let unsigned = detail.to_ascii_lowercase().contains("not signed");
        CodesignStatus {
          checked: true,
          signed: Some(!unsigned),
          valid: if unsigned { None } else { Some(false) },
          detail,
        }
      }
      Err(err) => CodesignStatus {
        checked: false,
        signed: None,
        valid: None,
        detail: format!("failed to invoke codesign: {err}"),
      },
    }
  }
  #[cfg(not(target_os = "macos"))]
  {
    let _ = app_root;
    CodesignStatus {
      checked: false,
      signed: None,
      valid: None,
      detail: "codesign verification skipped (not running on macOS)".to_string(),
    }
  }
}
