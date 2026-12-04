use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use serde_json::Value;
use tauri::Manager;

#[cfg(windows)]
use windows::core::{HSTRING, PCWSTR};
#[cfg(windows)]
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
#[cfg(windows)]
use windows::Win32::UI::Shell::{
    ShellExecuteW, SE_ERR_ACCESSDENIED, SE_ERR_ASSOCINCOMPLETE, SE_ERR_DDEBUSY, SE_ERR_DDEFAIL,
    SE_ERR_DDETIMEOUT, SE_ERR_DLLNOTFOUND, SE_ERR_FNF, SE_ERR_NOASSOC, SE_ERR_OOM, SE_ERR_PNF,
    SE_ERR_SHARE,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_OK, SW_SHOWNORMAL,
};

const GROUPS_FILE: &str = "groups.json";
const GROUPS_TMP_FILE: &str = "groups.json.tmp";
const GROUPS_BAK_FILE: &str = "groups.json.bak";
const GROUPS_VERSION: u64 = 1;
const APP_IDENTIFIER: &str = "com.rey-martin.app-launcher";
const MAX_GROUP_NAME_LEN: usize = 64;

fn validate_group_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Group name cannot be empty".to_string());
    }
    if trimmed != name {
        return Err("Group name cannot start or end with a space".to_string());
    }
    if name.chars().count() > MAX_GROUP_NAME_LEN {
        return Err(format!(
            "Group name must be {} characters or fewer",
            MAX_GROUP_NAME_LEN
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("Group name cannot contain control characters".to_string());
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Err("Group name cannot contain any of: < > : \" / \\ | ? *".to_string());
    }
    if name.ends_with('.') {
        return Err("Group name cannot end with a dot".to_string());
    }
    if is_reserved_group_name(name) {
        return Err("That name is reserved by Windows".to_string());
    }
    Ok(())
}

fn is_reserved_group_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (&stem[..3] == "COM" || &stem[..3] == "LPT")
        && (b'1'..=b'9').contains(&bytes[3])
}

fn app_data_dir() -> Result<PathBuf, String> {
    Ok(dirs::data_dir()
        .ok_or("Could not find the application data directory.")?
        .join(APP_IDENTIFIER))
}

// The temp file has a fixed name, so serialize writers in this process.
static GROUPS_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(serde::Deserialize, serde::Serialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
enum LaunchEntry {
    App { path: String },
    File { path: String, opener: Option<String> },
}

#[cfg(windows)]
fn shell_execute_error(code: isize) -> String {
    match code as u32 {
        0 => "out of memory".to_string(),
        SE_ERR_FNF => "file not found".to_string(),
        SE_ERR_PNF => "path not found".to_string(),
        SE_ERR_ACCESSDENIED => "access denied".to_string(),
        SE_ERR_OOM => "out of memory".to_string(),
        SE_ERR_SHARE => "sharing violation".to_string(),
        SE_ERR_ASSOCINCOMPLETE => "file association is incomplete".to_string(),
        SE_ERR_DDETIMEOUT => "DDE operation timed out".to_string(),
        SE_ERR_DDEFAIL => "DDE operation failed".to_string(),
        SE_ERR_DDEBUSY => "DDE operation is busy".to_string(),
        SE_ERR_NOASSOC => "no application is associated with this file".to_string(),
        SE_ERR_DLLNOTFOUND => "a required DLL was not found".to_string(),
        _ => format!("ShellExecuteW failed (error {})", code),
    }
}

#[cfg(windows)]
fn open_with_default_app(path: &str) -> Result<(), String> {
    // ShellExecuteW can invoke COM-based shell extensions, so make sure this
    // thread is in an apartment-threaded COM apartment for the call.
    let com_initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();

    let file = HSTRING::from(path);
    let result = unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            &file,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };

    if com_initialized {
        unsafe { CoUninitialize() };
    }

    let code = result.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(shell_execute_error(code))
    }
}

#[cfg(not(windows))]
fn open_with_default_app(path: &str) -> Result<(), String> {
    tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
}

fn launch_entries(entries: &[LaunchEntry]) -> Result<(), String> {
    let mut errors = Vec::new();

    for entry in entries {
        let label = match entry {
            LaunchEntry::App { path } | LaunchEntry::File { path, .. } => path.as_str(),
        };
        let result = match entry {
            LaunchEntry::App { path } => std::process::Command::new(path)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string()),
            LaunchEntry::File { path, opener: Some(opener) } => std::process::Command::new(opener)
                .arg(path)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string()),
            LaunchEntry::File { path, opener: None } => open_with_default_app(path),
        };
        if let Err(e) = result {
            errors.push(format!("{}: {}", label, e));
        }
    }

    if errors.is_empty() {
        return Ok(());
    }

    let total = entries.len();
    let succeeded = total - errors.len();
    let summary = if succeeded == 0 {
        format!(
            "Failed to launch {} item{}",
            total,
            if total == 1 { "" } else { "s" }
        )
    } else {
        format!("Launched {} of {} items", succeeded, total)
    };

    Err(format!("{}\n{}", summary, errors.join("\n")))
}

fn parse_entries(value: &serde_json::Value) -> Vec<LaunchEntry> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    if let Some(s) = v.as_str() {
                        Some(LaunchEntry::App { path: s.to_string() })
                    } else {
                        serde_json::from_value(v.clone()).ok()
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

// ── Group persistence ────────────────────────────────────────────────────

fn is_versioned_groups_object(map: &serde_json::Map<String, Value>) -> bool {
    if map.get("version").map(Value::is_number).unwrap_or(false) {
        return map.get("groups").map(Value::is_array).unwrap_or(false);
    }

    match map.get("groups").and_then(Value::as_array) {
        Some(groups) => {
            groups.is_empty()
                || groups
                    .iter()
                    .all(|g| g.get("name").map(Value::is_string).unwrap_or(false))
        }
        None => false,
    }
}

/// Accepts the current versioned wrapper, the bare array of groups, and the
/// legacy `{ name: entries[] }` object map. Returns just the group list.
fn normalize_groups(value: &Value) -> Result<Vec<Value>, String> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => {
            if map.get("version").map(Value::is_number).unwrap_or(false)
                || is_versioned_groups_object(map)
            {
                map.get("groups")
                    .and_then(Value::as_array)
                    .cloned()
                    .ok_or_else(|| "Invalid groups.json: missing \"groups\" array".to_string())
            } else {
                Ok(map
                    .iter()
                    .map(|(name, apps)| {
                        let apps = if apps.is_array() {
                            apps.clone()
                        } else {
                            Value::Array(Vec::new())
                        };
                        serde_json::json!({ "name": name, "apps": apps })
                    })
                    .collect())
            }
        }
        _ => Err("Invalid groups.json format".to_string()),
    }
}

fn is_legacy_groups_value(value: &Value) -> bool {
    match value {
        Value::Array(_) => true,
        Value::Object(map) => !is_versioned_groups_object(map),
        _ => false,
    }
}

fn versioned_groups_json(groups: &[Value]) -> Value {
    serde_json::json!({
        "version": GROUPS_VERSION,
        "groups": groups,
    })
}

#[derive(Debug)]
struct ReadGroups {
    data: Value,
    legacy: bool,
}

fn read_groups_file(dir: &Path) -> Result<Option<ReadGroups>, String> {
    let path = dir.join(GROUPS_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Could not read {}: {}", path.display(), e)),
    };

    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Could not parse {}: {}", path.display(), e))?;
    let legacy = is_legacy_groups_value(&value);
    let groups = normalize_groups(&value)?;

    Ok(Some(ReadGroups {
        data: versioned_groups_json(&groups),
        legacy,
    }))
}

/// Write a complete file to `groups.json.tmp`, sync it, optionally copy the
/// current `groups.json` to `groups.json.bak`, then rename the temp file into
/// place. The temp file is removed on any failure.
fn write_groups_file(dir: &Path, data: &[u8], backup_existing: bool) -> Result<(), String> {
    let _guard = GROUPS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let target = dir.join(GROUPS_FILE);
    let tmp = dir.join(GROUPS_TMP_FILE);
    let bak = dir.join(GROUPS_BAK_FILE);

    fs::create_dir_all(dir)
        .map_err(|e| format!("Could not create {}: {}", dir.display(), e))?;

    let write_result = (|| -> Result<(), String> {
        let mut file = File::create(&tmp)
            .map_err(|e| format!("Could not create {}: {}", tmp.display(), e))?;
        file.write_all(data)
            .map_err(|e| format!("Could not write {}: {}", tmp.display(), e))?;
        file.flush()
            .map_err(|e| format!("Could not flush {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("Could not sync {}: {}", tmp.display(), e))?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if backup_existing && target.exists() {
        if let Err(e) = fs::copy(&target, &bak) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Could not back up {}: {}", target.display(), e));
        }
    }

    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace {}: {}", target.display(), e));
    }

    Ok(())
}

fn validate_saved_entry(
    entry: &Value,
    group_index: usize,
    entry_index: usize,
) -> Result<(), String> {
    let location = format!("groups[{}].apps[{}]", group_index, entry_index);
    let entry = entry
        .as_object()
        .ok_or_else(|| format!("Invalid groups data: {} must be an object", location))?;

    if entry.contains_key("id") {
        return Err(format!(
            "Invalid groups data: {} must not contain an \"id\" field",
            location
        ));
    }

    let entry_type = entry
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid groups data: {} is missing a string \"type\"", location))?;

    let path = entry
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Invalid groups data: {} is missing a string \"path\"", location))?;
    if path.is_empty() {
        return Err(format!(
            "Invalid groups data: {} path cannot be empty",
            location
        ));
    }

    match entry_type {
        "app" => {
            if entry.len() != 2 {
                return Err(format!(
                    "Invalid groups data: {} has unexpected fields for an app entry",
                    location
                ));
            }
        }
        "file" => {
            match entry.get("opener") {
                Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(format!(
                        "Invalid groups data: {}.opener must be a string or null",
                        location
                    ))
                }
                None => {
                    return Err(format!(
                        "Invalid groups data: {} is missing \"opener\"",
                        location
                    ))
                }
            }
            if entry.len() != 3 {
                return Err(format!(
                    "Invalid groups data: {} has unexpected fields for a file entry",
                    location
                ));
            }
        }
        other => {
            return Err(format!(
                "Invalid groups data: {} has unknown type \"{}\"",
                location, other
            ))
        }
    }

    Ok(())
}

/// Validate the exact on-disk payload shape before anything is written. Group
/// names only have to be strings here: Step 4's naming rules intentionally do
/// not apply to already-saved groups.
fn validate_saved_groups(value: &Value) -> Result<&Vec<Value>, String> {
    let root = value
        .as_object()
        .ok_or_else(|| "Invalid groups data: expected a JSON object".to_string())?;

    let version = root
        .get("version")
        .ok_or_else(|| "Invalid groups data: missing \"version\"".to_string())?;
    match version.as_u64() {
        Some(v) if v == GROUPS_VERSION => {}
        Some(v) => {
            return Err(format!(
                "Invalid groups data: unsupported version {} (expected {})",
                v, GROUPS_VERSION
            ))
        }
        None => {
            return Err(format!(
                "Invalid groups data: \"version\" must be {}",
                GROUPS_VERSION
            ))
        }
    }

    let groups = root
        .get("groups")
        .ok_or_else(|| "Invalid groups data: missing \"groups\"".to_string())?
        .as_array()
        .ok_or_else(|| "Invalid groups data: \"groups\" must be an array".to_string())?;

    for (group_index, group) in groups.iter().enumerate() {
        let group = group.as_object().ok_or_else(|| {
            format!(
                "Invalid groups data: groups[{}] must be an object",
                group_index
            )
        })?;

        match group.get("name") {
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err(format!(
                    "Invalid groups data: groups[{}].name must be a string",
                    group_index
                ))
            }
            None => {
                return Err(format!(
                    "Invalid groups data: groups[{}] is missing \"name\"",
                    group_index
                ))
            }
        }

        let apps = group
            .get("apps")
            .ok_or_else(|| {
                format!(
                    "Invalid groups data: groups[{}] is missing \"apps\"",
                    group_index
                )
            })?
            .as_array()
            .ok_or_else(|| {
                format!(
                    "Invalid groups data: groups[{}].apps must be an array",
                    group_index
                )
            })?;

        for (entry_index, entry) in apps.iter().enumerate() {
            validate_saved_entry(entry, group_index, entry_index)?;
        }
    }

    Ok(groups)
}

fn save_groups_to_dir(dir: &Path, data: &str) -> Result<(), String> {
    // Validate before touching any file so bad input can never clobber data.
    let value: Value =
        serde_json::from_str(data).map_err(|e| format!("Invalid groups data: {}", e))?;
    let groups = validate_saved_groups(&value)?;
    let normalized = versioned_groups_json(groups);
    let serialized = serde_json::to_string(&normalized).map_err(|e| e.to_string())?;

    write_groups_file(dir, serialized.as_bytes(), true)
}

fn restore_groups_from_dir(dir: &Path) -> Result<Value, String> {
    let bak = dir.join(GROUPS_BAK_FILE);
    let raw = fs::read_to_string(&bak)
        .map_err(|e| format!("Could not read {}: {}", bak.display(), e))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Could not parse {}: {}", bak.display(), e))?;
    let groups = normalize_groups(&value)?;
    let normalized = versioned_groups_json(&groups);
    let serialized = serde_json::to_string(&normalized).map_err(|e| e.to_string())?;

    // Do not back up the corrupt target here: that would overwrite the good
    // backup we just restored from.
    write_groups_file(dir, serialized.as_bytes(), false)?;
    Ok(normalized)
}

fn start_fresh_in_dir(dir: &Path) -> Result<(), String> {
    let _guard = GROUPS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let target = dir.join(GROUPS_FILE);
    let tmp = dir.join(GROUPS_TMP_FILE);
    let _ = fs::remove_file(&tmp);

    match fs::metadata(&target) {
        Ok(_) => {
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let destination = dir.join(format!("groups.corrupt-{}.json", millis));
            fs::rename(&target, &destination).map_err(|e| {
                format!(
                    "Could not move {} to {}: {}",
                    target.display(),
                    destination.display(),
                    e
                )
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Could not inspect {}: {}", target.display(), e)),
    }
}

fn read_group_entries(dir: &Path, group_name: &str) -> Result<Vec<LaunchEntry>, String> {
    let file = read_groups_file(dir)?
        .ok_or_else(|| format!("{} not found", dir.join(GROUPS_FILE).display()))?;
    let groups = file
        .data
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "Invalid groups.json format".to_string())?;

    let apps = groups
        .iter()
        .find(|g| g.get("name").and_then(Value::as_str) == Some(group_name))
        .and_then(|g| g.get("apps"));

    Ok(apps.map(parse_entries).unwrap_or_default())
}

/// Like `read_group_entries`, but reports a missing group instead of returning
/// an empty list so callers can tell "no such group" from "group has no apps".
fn read_named_group(dir: &Path, group_name: &str) -> Result<Vec<LaunchEntry>, String> {
    let groups_path = dir.join(GROUPS_FILE);
    if !groups_path.is_file() {
        return Err(format!("Could not find {}.", groups_path.display()));
    }

    let file = read_groups_file(dir)?
        .ok_or_else(|| format!("Could not find {}.", groups_path.display()))?;
    let groups = file
        .data
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "Invalid groups.json format".to_string())?;

    let group = groups
        .iter()
        .find(|g| g.get("name").and_then(Value::as_str) == Some(group_name))
        .ok_or_else(|| format!("Group '{}' not found.", group_name))?;

    Ok(group.get("apps").map(parse_entries).unwrap_or_default())
}

#[tauri::command]
fn launch_apps(entries: Vec<LaunchEntry>) -> Result<(), String> {
    launch_entries(&entries)
}

#[tauri::command]
fn path_exists(path: String) -> bool {
    Path::new(&path).exists()
}

#[tauri::command]
fn save_groups(app: tauri::AppHandle, data: String) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    save_groups_to_dir(&dir, &data)
}

#[derive(serde::Serialize)]
struct LoadGroupsResult {
    status: &'static str,
    data: Option<Value>,
    message: Option<String>,
    backup_available: bool,
    legacy: bool,
}

#[tauri::command]
fn load_groups(app: tauri::AppHandle) -> Result<LoadGroupsResult, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let backup_available = dir.join(GROUPS_BAK_FILE).is_file();

    match read_groups_file(&dir) {
        Ok(Some(file)) => Ok(LoadGroupsResult {
            status: "ok",
            data: Some(file.data),
            message: None,
            backup_available,
            legacy: file.legacy,
        }),
        Ok(None) => Ok(LoadGroupsResult {
            status: "missing",
            data: None,
            message: None,
            backup_available,
            legacy: false,
        }),
        Err(e) => Ok(LoadGroupsResult {
            status: "error",
            data: None,
            message: Some(e),
            backup_available,
            legacy: false,
        }),
    }
}

#[tauri::command]
fn restore_groups(app: tauri::AppHandle) -> Result<Value, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    restore_groups_from_dir(&dir)
}

#[tauri::command]
fn start_fresh(app: tauri::AppHandle) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    start_fresh_in_dir(&dir)
}

const WRITE_SHORTCUT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($env:ONECLICK_SHORTCUT_PATH)
$shortcut.TargetPath = $env:ONECLICK_TARGET_PATH
$shortcut.Arguments = $env:ONECLICK_ARGUMENTS
$shortcut.Description = $env:ONECLICK_DESCRIPTION
$shortcut.Save()
"#;

const READ_SHORTCUT_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($env:ONECLICK_SHORTCUT_PATH)
[Console]::Out.Write($shortcut.TargetPath)
"#;

fn desktop_shortcut_path(group_name: &str) -> Result<PathBuf, String> {
    let desktop = dirs::desktop_dir().ok_or("Could not find the desktop directory.")?;
    Ok(desktop.join(format!("{}.lnk", group_name)))
}

fn read_shortcut_target(shortcut: &Path) -> Result<Option<String>, String> {
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            READ_SHORTCUT_SCRIPT,
        ])
        .env("ONECLICK_SHORTCUT_PATH", shortcut)
        .output()
        .map_err(|e| format!("Failed to read shortcut: {}", e))?;

    if !output.status.success() {
        return Err(format!(
            "Could not read shortcut {}: {}",
            shortcut.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let target = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(if target.is_empty() {
        None
    } else {
        Some(target)
    })
}

fn shortcut_targets_this_exe(shortcut: &Path) -> Result<bool, String> {
    let Some(target) = read_shortcut_target(shortcut)? else {
        return Ok(false);
    };
    let exe = env::current_exe()
        .map_err(|e| format!("Could not find the OneClick executable: {}", e))?;
    Ok(target.eq_ignore_ascii_case(&exe.to_string_lossy()))
}

fn write_shortcut(group_name: &str, shortcut: &Path) -> Result<(), String> {
    let exe = env::current_exe()
        .map_err(|e| format!("Could not find the OneClick executable: {}", e))?;
    let arguments = format!("--launch \"{}\"", group_name);
    let description = format!("Launch group: {}", group_name);

    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WRITE_SHORTCUT_SCRIPT,
        ])
        .env("ONECLICK_SHORTCUT_PATH", shortcut)
        .env("ONECLICK_TARGET_PATH", &exe)
        .env("ONECLICK_ARGUMENTS", arguments)
        .env("ONECLICK_DESCRIPTION", description)
        .output()
        .map_err(|e| format!("Failed to run PowerShell: {}", e))?;

    if !output.status.success() {
        return Err(format!(
            "PowerShell error: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

#[derive(serde::Serialize)]
struct ShortcutOutcome {
    changed: bool,
    foreign: bool,
    message: String,
}

impl ShortcutOutcome {
    fn no_change(message: impl Into<String>) -> Self {
        Self {
            changed: false,
            foreign: false,
            message: message.into(),
        }
    }

    fn not_ours(message: impl Into<String>) -> Self {
        Self {
            changed: false,
            foreign: true,
            message: message.into(),
        }
    }

    fn updated(message: impl Into<String>) -> Self {
        Self {
            changed: true,
            foreign: false,
            message: message.into(),
        }
    }
}

#[tauri::command]
fn create_shortcut(app: tauri::AppHandle, group_name: String) -> Result<(), String> {
    validate_group_name(&group_name)?;

    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let entries = read_named_group(&dir, &group_name)?;
    if entries.is_empty() {
        return Err(format!(
            "Group '{}' is empty. Add at least one entry before creating a shortcut.",
            group_name
        ));
    }

    let shortcut = desktop_shortcut_path(&group_name)?;
    if shortcut.exists() && !shortcut_targets_this_exe(&shortcut).unwrap_or(false) {
        return Err(format!(
            "A different shortcut or file named {}.lnk already exists on the desktop",
            group_name
        ));
    }

    write_shortcut(&group_name, &shortcut)
}

#[tauri::command]
fn rename_shortcut(old_name: String, new_name: String) -> Result<ShortcutOutcome, String> {
    validate_group_name(&new_name)?;

    let old_path = desktop_shortcut_path(&old_name)?;
    let new_path = desktop_shortcut_path(&new_name)?;

    if !old_path.exists() {
        return Ok(ShortcutOutcome::no_change("No shortcut to update"));
    }
    if !shortcut_targets_this_exe(&old_path).unwrap_or(false) {
        return Ok(ShortcutOutcome::not_ours(format!(
            "A different shortcut named {}.lnk was left untouched",
            old_name
        )));
    }

    // A case-only rename resolves to the same Windows file, so rewrite it in
    // place instead of removing the shortcut we just wrote.
    if old_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&new_path.to_string_lossy())
    {
        write_shortcut(&new_name, &old_path)?;
        return Ok(ShortcutOutcome::updated("Shortcut updated"));
    }

    if new_path.exists() && !shortcut_targets_this_exe(&new_path).unwrap_or(false) {
        return Err(format!(
            "A different shortcut or file named {}.lnk already exists on the desktop",
            new_name
        ));
    }

    write_shortcut(&new_name, &new_path)?;
    fs::remove_file(&old_path).map_err(|e| {
        format!(
            "Created the new shortcut but could not remove {}: {}",
            old_path.display(),
            e
        )
    })?;

    Ok(ShortcutOutcome::updated("Shortcut updated"))
}

#[tauri::command]
fn delete_shortcut(name: String) -> Result<ShortcutOutcome, String> {
    let path = desktop_shortcut_path(&name)?;

    if !path.exists() {
        return Ok(ShortcutOutcome::no_change("No shortcut to remove"));
    }
    if !shortcut_targets_this_exe(&path).unwrap_or(false) {
        return Ok(ShortcutOutcome::not_ours(format!(
            "A different shortcut named {}.lnk was left untouched",
            name
        )));
    }

    fs::remove_file(&path).map_err(|e| format!("Could not remove {}: {}", path.display(), e))?;

    Ok(ShortcutOutcome::updated("Shortcut removed"))
}

#[tauri::command]
fn launch_group(app: tauri::AppHandle, group_name: String) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let entries = read_group_entries(&dir, &group_name)?;

    if entries.is_empty() {
        return Err("No apps in this group".to_string());
    }

    launch_entries(&entries)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AppEntry {
    name: String,
    path: String,
}

#[tauri::command]
fn list_installed_apps() -> Vec<AppEntry> {
    let ps_script = r#"
$dirs = @(
    "$env:ProgramData\Microsoft\Windows\Start Menu\Programs",
    "$env:APPDATA\Microsoft\Windows\Start Menu\Programs"
)
$shell = New-Object -ComObject WScript.Shell
$result = @()
foreach ($dir in $dirs) {
    if (!(Test-Path $dir)) { continue }
    Get-ChildItem $dir -Recurse -Filter *.lnk | ForEach-Object {
        try {
            $s = $shell.CreateShortcut($_.FullName)
            if ($s.TargetPath -and $s.TargetPath -match '\.exe$' -and (Test-Path $s.TargetPath)) {
                $result += [PSCustomObject]@{
                    name = $_.BaseName
                    path = $s.TargetPath
                }
            }
        } catch {}
    }
}
$result | ConvertTo-Json -Compress
"#;

    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_script])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                String::from_utf8(o.stdout).ok()
            } else {
                None
            }
        })
        .unwrap_or_else(|| "[]".to_string());

    let mut seen = HashSet::new();
    let mut apps: Vec<AppEntry> = serde_json::from_str(&output).unwrap_or_default();
    apps.retain(|a| seen.insert(a.path.to_lowercase()));
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = env::args().collect();

    if let Some(group_name) = headless_group_name(&args) {
        if let Err(message) = run_headless(&group_name) {
            show_headless_error(&message);
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_resizable(false);
                let _ = window.set_maximizable(false);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            launch_apps,
            path_exists,
            save_groups,
            load_groups,
            restore_groups,
            start_fresh,
            create_shortcut,
            rename_shortcut,
            delete_shortcut,
            launch_group,
            list_installed_apps,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Returns the group to launch in headless mode, if the command line asks for
/// one. The `--launch "<name>"` form is current; a bare first argument is the
/// legacy shortcut form. Any other leading flag means "start the GUI".
fn headless_group_name(args: &[String]) -> Option<String> {
    let mut args = args.iter().skip(1);
    match args.next() {
        Some(arg) if arg == "--launch" => args.next().cloned(),
        Some(arg) if !arg.starts_with('-') => Some(arg.clone()),
        _ => None,
    }
}

#[cfg(windows)]
fn show_headless_error(message: &str) {
    let text = HSTRING::from(message);
    unsafe {
        MessageBoxW(
            None,
            &text,
            windows::core::w!("OneClick"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_headless_error(message: &str) {
    eprintln!("OneClick: {}", message);
}

fn run_headless(group_name: &str) -> Result<(), String> {
    let dir = app_data_dir()?;
    let entries = read_named_group(&dir, group_name)?;

    if entries.is_empty() {
        return Err(format!(
            "Group '{}' is empty. Add at least one entry before launching it.",
            group_name
        ));
    }

    launch_entries(&entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "oneclick-test-{}-{}-{}",
            name,
            std::process::id(),
            unique
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    fn write_json(dir: &Path, value: &Value) {
        fs::write(
            dir.join(GROUPS_FILE),
            serde_json::to_string(value).unwrap(),
        )
        .unwrap();
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let dir = temp_dir("missing");
        assert!(read_groups_file(&dir).unwrap().is_none());
        cleanup(&dir);
    }

    #[test]
    fn bare_array_loads_and_saves_as_versioned() {
        let dir = temp_dir("bare-array");
        write_json(
            &dir,
            &json!([
                {
                    "name": "Work",
                    "apps": [
                        "C:\\Windows\\notepad.exe",
                        { "type": "file", "path": "C:\\note.txt", "opener": null }
                    ]
                }
            ]),
        );

        let file = read_groups_file(&dir).unwrap().unwrap();
        assert!(file.legacy);
        assert_eq!(file.data["version"], json!(1));
        assert_eq!(file.data["groups"][0]["name"], json!("Work"));
        assert_eq!(file.data["groups"][0]["apps"].as_array().unwrap().len(), 2);

        // The frontend normalizes the legacy string entry before saving.
        let normalized = json!({
            "version": 1,
            "groups": [{
                "name": "Work",
                "apps": [
                    { "type": "app", "path": "C:\\Windows\\notepad.exe" },
                    { "type": "file", "path": "C:\\note.txt", "opener": null }
                ]
            }]
        });
        save_groups_to_dir(&dir, &normalized.to_string()).unwrap();
        let saved = read_json(&dir.join(GROUPS_FILE));
        assert_eq!(saved["version"], json!(1));
        assert_eq!(saved["groups"][0]["name"], json!("Work"));
        assert!(!dir.join(GROUPS_TMP_FILE).exists());
        cleanup(&dir);
    }

    #[test]
    fn legacy_object_map_loads_correctly() {
        let dir = temp_dir("legacy-map");
        write_json(
            &dir,
            &json!({
                "Games": ["C:\\game.exe"],
                "Docs": [{ "type": "file", "path": "C:\\doc.txt", "opener": "notepad.exe" }],
                "version": ["C:\\legacy.exe"]
            }),
        );

        let file = read_groups_file(&dir).unwrap().unwrap();
        assert!(file.legacy);
        let groups = file.data["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 3);

        let games = groups
            .iter()
            .find(|g| g["name"] == json!("Games"))
            .unwrap();
        assert_eq!(games["apps"][0], json!("C:\\game.exe"));

        let docs = groups.iter().find(|g| g["name"] == json!("Docs")).unwrap();
        assert_eq!(docs["apps"][0]["type"], json!("file"));
        assert_eq!(docs["apps"][0]["opener"], json!("notepad.exe"));

        let version = groups
            .iter()
            .find(|g| g["name"] == json!("version"))
            .unwrap();
        assert_eq!(version["apps"][0], json!("C:\\legacy.exe"));
        cleanup(&dir);
    }

    #[test]
    fn versioned_file_loads_without_legacy_flag() {
        let dir = temp_dir("versioned");
        write_json(
            &dir,
            &json!({
                "version": 1,
                "groups": [{ "name": "New", "apps": ["C:\\app.exe"] }]
            }),
        );

        let file = read_groups_file(&dir).unwrap().unwrap();
        assert!(!file.legacy);
        assert_eq!(file.data["groups"][0]["name"], json!("New"));
        cleanup(&dir);
    }

    #[test]
    fn corrupt_file_is_reported_and_never_overwritten_by_invalid_save() {
        let dir = temp_dir("corrupt");
        let target = dir.join(GROUPS_FILE);
        let corrupt = "{\"version\":1,\"groups\":[";
        fs::write(&target, corrupt).unwrap();

        let load_err = read_groups_file(&dir).unwrap_err();
        assert!(load_err.contains("Could not parse"));

        let save_err = save_groups_to_dir(&dir, "not valid json").unwrap_err();
        assert!(save_err.contains("Invalid groups data"));

        assert_eq!(fs::read_to_string(&target).unwrap(), corrupt);
        assert!(!dir.join(GROUPS_TMP_FILE).exists());

        fs::write(&target, r#"{"version":1,"groups":"nope"}"#).unwrap();
        assert!(read_groups_file(&dir).is_err());

        cleanup(&dir);
    }

    #[test]
    fn save_accepts_valid_versioned_payload() {
        let dir = temp_dir("save-valid");
        let payload = json!({
            "version": 1,
            "groups": [{
                "name": "CON",
                "apps": [
                    { "type": "app", "path": "C:\\Windows\\notepad.exe" },
                    { "type": "file", "path": "C:\\note.txt", "opener": null },
                    { "type": "file", "path": "C:\\doc.txt", "opener": "C:\\Windows\\notepad.exe" }
                ]
            }]
        });

        save_groups_to_dir(&dir, &payload.to_string()).unwrap();
        assert_eq!(read_json(&dir.join(GROUPS_FILE)), payload);
        assert!(!dir.join(GROUPS_TMP_FILE).exists());
        cleanup(&dir);
    }

    #[test]
    fn save_rejects_invalid_shapes_without_touching_files() {
        let cases: [(&str, Value, &str); 9] = [
            ("missing version", json!({ "groups": [] }), "missing \"version\""),
            (
                "wrong version",
                json!({ "version": 2, "groups": [] }),
                "unsupported version 2",
            ),
            (
                "groups not an array",
                json!({ "version": 1, "groups": {} }),
                "\"groups\" must be an array",
            ),
            (
                "group name not a string",
                json!({ "version": 1, "groups": [{ "name": 1, "apps": [] }] }),
                "groups[0].name must be a string",
            ),
            (
                "apps not an array",
                json!({ "version": 1, "groups": [{ "name": "G", "apps": {} }] }),
                "groups[0].apps must be an array",
            ),
            (
                "unknown type",
                json!({
                    "version": 1,
                    "groups": [{ "name": "G", "apps": [{ "type": "folder", "path": "C:\\x" }] }]
                }),
                "groups[0].apps[0] has unknown type",
            ),
            (
                "empty path",
                json!({
                    "version": 1,
                    "groups": [{ "name": "G", "apps": [{ "type": "app", "path": "" }] }]
                }),
                "groups[0].apps[0] path cannot be empty",
            ),
            (
                "non-string opener",
                json!({
                    "version": 1,
                    "groups": [{
                        "name": "G",
                        "apps": [{ "type": "file", "path": "C:\\x", "opener": 5 }]
                    }]
                }),
                "groups[0].apps[0].opener must be a string or null",
            ),
            (
                "entry with id",
                json!({
                    "version": 1,
                    "groups": [{
                        "name": "G",
                        "apps": [{ "type": "app", "path": "C:\\x", "id": "leaked" }]
                    }]
                }),
                "must not contain an \"id\" field",
            ),
        ];

        for (label, payload, expected) in cases {
            let dir = temp_dir(label);
            let target = dir.join(GROUPS_FILE);
            let bak = dir.join(GROUPS_BAK_FILE);
            let target_before = "{\"version\":1,\"groups\":[{\"name\":\"Keep\",\"apps\":[]}]}";
            let bak_before = "{\"version\":1,\"groups\":[{\"name\":\"Bak\",\"apps\":[]}]}";
            fs::write(&target, target_before).unwrap();
            fs::write(&bak, bak_before).unwrap();

            let err = save_groups_to_dir(&dir, &payload.to_string()).unwrap_err();
            assert!(
                err.contains("Invalid groups data") && err.contains(expected),
                "{} produced: {}",
                label,
                err
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), target_before);
            assert_eq!(fs::read_to_string(&bak).unwrap(), bak_before);
            assert!(!dir.join(GROUPS_TMP_FILE).exists());
            cleanup(&dir);
        }
    }

    #[test]
    fn second_save_creates_backup_and_leaves_no_tmp() {
        let dir = temp_dir("backup");
        let target = dir.join(GROUPS_FILE);
        let bak = dir.join(GROUPS_BAK_FILE);
        let tmp = dir.join(GROUPS_TMP_FILE);

        save_groups_to_dir(
            &dir,
            &json!({ "version": 1, "groups": [{ "name": "First", "apps": [] }] }).to_string(),
        )
        .unwrap();
        assert!(!bak.exists());
        let first = fs::read_to_string(&target).unwrap();

        save_groups_to_dir(
            &dir,
            &json!({ "version": 1, "groups": [{ "name": "Second", "apps": [] }] }).to_string(),
        )
        .unwrap();

        assert!(bak.exists());
        assert_eq!(fs::read_to_string(&bak).unwrap(), first);
        assert_eq!(read_json(&target)["groups"][0]["name"], json!("Second"));
        assert!(!tmp.exists());
        cleanup(&dir);
    }

    #[test]
    fn restore_uses_backup_and_keeps_it_intact() {
        let dir = temp_dir("restore");
        let target = dir.join(GROUPS_FILE);
        let bak = dir.join(GROUPS_BAK_FILE);
        let tmp = dir.join(GROUPS_TMP_FILE);

        fs::write(&target, "{ broken").unwrap();
        let good = json!({ "Restored": ["C:\\keep.exe"] });
        let good_raw = serde_json::to_string(&good).unwrap();
        fs::write(&bak, &good_raw).unwrap();

        let restored = restore_groups_from_dir(&dir).unwrap();
        assert_eq!(restored["version"], json!(1));
        assert_eq!(restored["groups"][0]["name"], json!("Restored"));
        assert_eq!(fs::read_to_string(&target).unwrap(), serde_json::to_string(&restored).unwrap());
        assert_eq!(fs::read_to_string(&bak).unwrap(), good_raw);
        assert!(!tmp.exists());
        cleanup(&dir);
    }

    #[test]
    fn restore_without_valid_backup_fails() {
        let dir = temp_dir("restore-missing");
        let target = dir.join(GROUPS_FILE);
        let bad = "{ broken";
        fs::write(&target, bad).unwrap();

        assert!(restore_groups_from_dir(&dir).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), bad);

        fs::write(dir.join(GROUPS_BAK_FILE), "also broken").unwrap();
        assert!(restore_groups_from_dir(&dir).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), bad);
        cleanup(&dir);
    }

    #[test]
    fn start_fresh_renames_corrupt_file_and_removes_tmp() {
        let dir = temp_dir("fresh");
        let target = dir.join(GROUPS_FILE);
        let tmp = dir.join(GROUPS_TMP_FILE);
        let bad = "{ broken";
        fs::write(&target, bad).unwrap();
        fs::write(&tmp, "stale").unwrap();

        start_fresh_in_dir(&dir).unwrap();
        assert!(!target.exists());
        assert!(!tmp.exists());

        let corrupt_files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("groups.corrupt-") && name.ends_with(".json"))
            .collect();
        assert_eq!(corrupt_files.len(), 1);
        assert_eq!(fs::read_to_string(dir.join(&corrupt_files[0])).unwrap(), bad);

        // Saving is possible again afterwards.
        save_groups_to_dir(&dir, &json!({ "version": 1, "groups": [{ "name": "Fresh", "apps": [] }] }).to_string()).unwrap();
        assert_eq!(read_json(&target)["groups"][0]["name"], json!("Fresh"));
        cleanup(&dir);
    }

    #[test]
    fn group_lookup_accepts_versioned_bare_and_legacy_shapes() {
        let cases = [
            json!([{ "name": "G", "apps": ["C:\\a.exe"] }]),
            json!({ "G": ["C:\\a.exe"] }),
            json!({ "version": 1, "groups": [{ "name": "G", "apps": ["C:\\a.exe"] }] }),
        ];

        for (index, value) in cases.iter().enumerate() {
            let dir = temp_dir(&format!("lookup-{}", index));
            write_json(&dir, value);

            let entries = read_group_entries(&dir, "G").unwrap();
            assert_eq!(entries.len(), 1);
            match &entries[0] {
                LaunchEntry::App { path } => assert_eq!(path, "C:\\a.exe"),
                LaunchEntry::File { .. } => panic!("expected app entry"),
            }

            assert!(read_group_entries(&dir, "Nope").unwrap().is_empty());
            cleanup(&dir);
        }
    }

    #[test]
    fn tauri_config_identifier_matches_app_identifier() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
        let raw = fs::read_to_string(&config_path).unwrap();
        let config: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(config["identifier"].as_str(), Some(APP_IDENTIFIER));
    }

    #[test]
    fn group_name_validation_rejects_invalid_names() {
        let long_name = "x".repeat(MAX_GROUP_NAME_LEN + 1);
        let invalid = [
            "",
            "   ",
            long_name.as_str(),
            "a<b",
            "a:b",
            "a/b",
            "a\\b",
            "a\"b",
            "a?b",
            "a*b",
            "trailing.",
            "trailing ",
            " leading",
            "CON",
            "nul",
            "LPT1.txt",
        ];
        for name in invalid {
            assert!(
                validate_group_name(name).is_err(),
                "expected {:?} to be invalid",
                name
            );
        }

        for name in ["Games", "O'Brien's Setup", "a b", "CONSOLE", "LPT10", "com1x"] {
            assert!(
                validate_group_name(name).is_ok(),
                "expected {:?} to be valid",
                name
            );
        }
    }

    #[test]
    fn headless_arguments_accept_launch_flag_bare_name_and_gui_flags() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            headless_group_name(&args(&["OneClick.exe", "--launch", "O'Brien's Setup"])),
            Some("O'Brien's Setup".to_string())
        );
        assert_eq!(
            headless_group_name(&args(&["OneClick.exe", "Legacy Group"])),
            Some("Legacy Group".to_string())
        );
        assert_eq!(headless_group_name(&args(&["OneClick.exe", "--anything"])), None);
        assert_eq!(headless_group_name(&args(&["OneClick.exe", "--launch"])), None);
        assert_eq!(headless_group_name(&args(&["OneClick.exe"])), None);
    }
}
