use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use serde_json::Value;
use tauri::Manager;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const GROUPS_FILE: &str = "groups.json";
const GROUPS_TMP_FILE: &str = "groups.json.tmp";
const GROUPS_BAK_FILE: &str = "groups.json.bak";
const GROUPS_VERSION: u64 = 1;

// The temp file has a fixed name, so serialize writers in this process.
static GROUPS_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(serde::Deserialize, serde::Serialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
enum LaunchEntry {
    App { path: String },
    File { path: String, opener: Option<String> },
}

fn launch_entries(entries: &[LaunchEntry]) -> Result<(), String> {
    let mut errors = Vec::new();
    for entry in entries {
        let label = match entry {
            LaunchEntry::App { path } | LaunchEntry::File { path, .. } => path.as_str(),
        };
        let result = match entry {
            LaunchEntry::App { path } => std::process::Command::new(path).spawn(),
            LaunchEntry::File { path, opener: Some(opener) } => {
                std::process::Command::new(opener).arg(path).spawn()
            }
            LaunchEntry::File { path, opener: None } => {
                let mut cmd = std::process::Command::new("cmd");
                cmd.args(["/C", "start", "", path]);
                #[cfg(windows)]
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn()
            }
        };
        if let Err(e) = result {
            errors.push(format!("{}: {}", label, e));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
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

fn save_groups_to_dir(dir: &Path, data: &str) -> Result<(), String> {
    // Validate before touching any file so bad input can never clobber data.
    let value: Value =
        serde_json::from_str(data).map_err(|e| format!("Invalid groups data: {}", e))?;
    let groups = normalize_groups(&value)?;
    let normalized = versioned_groups_json(&groups);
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

#[tauri::command]
fn launch_apps(entries: Vec<LaunchEntry>) -> Result<(), String> {
    launch_entries(&entries)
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

#[tauri::command]
fn create_shortcut(_app: tauri::AppHandle, group_name: String) -> Result<(), String> {
    let exe_path = env::current_exe().map_err(|e| e.to_string())?;
    let exe_str = exe_path.to_string_lossy();
    let desktop = dirs::desktop_dir().ok_or("Could not find desktop directory")?;
    let shortcut_path = desktop.join(format!("{}.lnk", group_name));
    let shortcut_str = shortcut_path.to_string_lossy();
    let safe_group = group_name.replace("'", "''");

    let ps_script = format!(
        "$s = New-Object -ComObject WScript.Shell; \
         $c = $s.CreateShortcut('{shortcut_str}'); \
         $c.TargetPath = '{exe_str}'; \
         $c.Arguments = '\"{safe_group}\"'; \
         $c.Description = 'Launch group: {safe_group}'; \
         $c.Save()"
    );

    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_script])
        .output()
        .map_err(|e| format!("Failed to run PowerShell: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("PowerShell error: {}", stderr));
    }

    Ok(())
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

    if args.len() > 1 {
        let group_name = &args[1];
        let _ = run_headless(group_name);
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
            save_groups,
            load_groups,
            restore_groups,
            start_fresh,
            create_shortcut,
            launch_group,
            list_installed_apps,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn run_headless(group_name: &str) -> Result<(), String> {
    let dir = dirs::data_dir()
        .ok_or("Could not find data directory")?
        .join("com.rey-martin.app-launcher");

    let entries = read_group_entries(&dir, group_name)?;

    if entries.is_empty() {
        return Err(format!("Group '{}' not found or empty", group_name));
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

        save_groups_to_dir(&dir, &serde_json::to_string(&file.data).unwrap()).unwrap();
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
    fn second_save_creates_backup_and_leaves_no_tmp() {
        let dir = temp_dir("backup");
        let target = dir.join(GROUPS_FILE);
        let bak = dir.join(GROUPS_BAK_FILE);
        let tmp = dir.join(GROUPS_TMP_FILE);

        save_groups_to_dir(
            &dir,
            &json!([{ "name": "First", "apps": [] }]).to_string(),
        )
        .unwrap();
        assert!(!bak.exists());
        let first = fs::read_to_string(&target).unwrap();

        save_groups_to_dir(
            &dir,
            &json!([{ "name": "Second", "apps": [] }]).to_string(),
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
        save_groups_to_dir(&dir, &json!([{ "name": "Fresh", "apps": [] }]).to_string()).unwrap();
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
}
