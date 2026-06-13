use std::collections::HashSet;
use std::env;
use tauri::Manager;

#[tauri::command]
fn launch_apps(paths: Vec<String>) -> Result<(), String> {
    let mut errors = Vec::new();
    for path in &paths {
        if let Err(e) = std::process::Command::new(path).spawn() {
            errors.push(format!("{}: {}", path, e));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[tauri::command]
fn save_groups(app: tauri::AppHandle, data: String) -> Result<(), String> {
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("groups.json");

    std::fs::create_dir_all(path.parent().unwrap())
        .map_err(|e| e.to_string())?;
    std::fs::write(path, data)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn load_groups(app: tauri::AppHandle) -> Result<String, String> {
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("groups.json");

    if !path.exists() {
        return Ok("{}".to_string());
    }

    std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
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
    let raw = load_groups(app.clone())?;
    let groups: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;

    if let Some(paths) = groups.get(&group_name).and_then(|v| v.as_array()) {
        let paths: Vec<String> = paths.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
        if paths.is_empty() {
            return Err("No apps in this group".to_string());
        }
        launch_apps(paths)
    } else {
        Err(format!("Group '{}' not found", group_name))
    }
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
            create_shortcut,
            launch_group,
            list_installed_apps,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn run_headless(group_name: &str) -> Result<(), String> {
    let app_data_dir = dirs::data_dir()
        .ok_or("Could not find data directory")?
        .join("com.rey-martin.app-launcher")
        .join("groups.json");

    let raw = std::fs::read_to_string(&app_data_dir).map_err(|e| format!("Could not read {}: {}", app_data_dir.display(), e))?;

    let groups: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;

    let paths: Vec<String> = if let Some(obj) = groups.as_object() {
        // old format: { "name": ["path1", "path2"] }
        obj.get(group_name)
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default()
    } else if let Some(arr) = groups.as_array() {
        // new format: [ { "name": "x", "apps": ["path1"] } ]
        arr.iter()
            .find(|v| v.get("name").and_then(|n| n.as_str()) == Some(group_name))
            .and_then(|v| v.get("apps"))
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default()
    } else {
        return Err("Invalid groups.json format".to_string());
    };

    if paths.is_empty() {
        return Err(format!("Group '{}' not found or empty", group_name));
    }

    let mut errors = Vec::new();
    for path in &paths {
        if let Err(e) = std::process::Command::new(path).spawn() {
            errors.push(format!("{}: {}", path, e));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}