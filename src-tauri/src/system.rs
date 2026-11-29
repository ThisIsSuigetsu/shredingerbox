//! Системные вещи Windows: права администратора, системный прокси,
//! список запущенных программ, открытие папки. На macOS - системный прокси через
//! networksetup, остальное - заглушки.

use serde::Serialize;

#[derive(Serialize, Clone)]
pub struct ProcInfo {
    pub name: String,
    pub exe: String,
}

#[tauri::command]
pub fn resolve_mac_app(path: std::path::PathBuf) -> Result<ProcInfo, String> {
    let invalid = crate::i18n::tr("Выбери приложение .app или исполняемый файл", "Choose an .app or an executable file");
    let (name, executable) = if path.is_dir() && path.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("app")) {
        let info = plist::Value::from_file(path.join("Contents/Info.plist")).map_err(|_| invalid)?;
        let exe = info.as_dictionary().and_then(|d| d.get("CFBundleExecutable"))
            .and_then(plist::Value::as_string).ok_or(invalid)?;
        if std::path::Path::new(exe).file_name().and_then(|s| s.to_str()) != Some(exe) {
            return Err(invalid.into());
        }
        (path.file_stem(), path.join("Contents/MacOS").join(exe))
    } else {
        (path.file_name(), path.clone())
    };
    let metadata = executable.metadata().map_err(|_| invalid)?;
    if !metadata.is_file() { return Err(invalid.into()); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 { return Err(invalid.into()); }
    }
    Ok(ProcInfo {
        name: name.and_then(|s| s.to_str()).ok_or(invalid)?.into(),
        exe: executable.file_name().and_then(|s| s.to_str()).ok_or(invalid)?.into(),
    })
}

#[cfg(test)]
#[test]
fn mac_app_rule_uses_bundle_executable() {
    let app = std::env::temp_dir().join(format!("Rule Test {}.app", rand::random::<u64>()));
    let contents = app.join("Contents");
    std::fs::create_dir_all(contents.join("MacOS")).unwrap();
    let executable = contents.join("MacOS/network-client");
    std::fs::write(&executable, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut info = plist::Dictionary::new();
    info.insert("CFBundleExecutable".into(), "network-client".into());
    plist::Value::Dictionary(info).to_file_binary(contents.join("Info.plist")).unwrap();
    let bundled = resolve_mac_app(app.clone()).unwrap();
    assert_eq!(bundled.name, app.file_stem().unwrap().to_str().unwrap());
    assert_eq!(bundled.exe, "network-client");
    assert_eq!(resolve_mac_app(executable.clone()).unwrap().exe, bundled.exe);
    std::fs::remove_file(executable).unwrap();
    assert!(resolve_mac_app(app.clone()).is_err());
    std::fs::remove_dir_all(app).unwrap();
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "wininet")]
    extern "system" {
        fn InternetSetOptionW(h: *mut c_void, option: u32, buf: *mut c_void, len: u32) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            op: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> *mut c_void;
    }

    const INTERNET_OPTION_REFRESH: u32 = 37;
    const INTERNET_OPTION_SETTINGS_CHANGED: u32 = 39;

    pub fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Сообщить системе и браузерам, что настройки прокси поменялись.
    pub fn refresh_inet() {
        unsafe {
            InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null_mut(), 0);
            InternetSetOptionW(std::ptr::null_mut(), INTERNET_OPTION_REFRESH, std::ptr::null_mut(), 0);
        }
    }

    /// Запустить программу с запросом UAC. true - пользователь согласился.
    pub fn run_elevated(exe: &std::path::Path, args: &str) -> bool {
        let op = wide(std::ffi::OsStr::new("runas"));
        let file = wide(exe.as_os_str());
        let params = wide(std::ffi::OsStr::new(args));
        let res = unsafe {
            ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), 1)
        };
        res as usize > 32
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::process::Command;

    const NETWORKSETUP: &str = "/usr/sbin/networksetup";

    /// Включённые сетевые службы («Wi-Fi», «Ethernet»). Первая строка вывода - пояснение,
    /// выключенные службы помечены «*».
    fn services() -> Vec<String> {
        let Ok(out) = Command::new(NETWORKSETUP).arg("-listallnetworkservices").output() else {
            return vec![];
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty() && !l.starts_with('*'))
            .map(str::to_string)
            .collect()
    }

    /// networksetup пишет ошибки в stdout и не всегда меняет код выхода.
    fn run(args: &[&str]) -> Result<(), String> {
        let out = Command::new(NETWORKSETUP).args(args).output().map_err(|e| e.to_string())?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if out.status.success() && !text.contains("Error") {
            Ok(())
        } else {
            Err(text.trim().to_string())
        }
    }

    /// Выполнить команды для каждой службы. Хватает, чтобы сработало хотя бы на одной.
    fn for_each_service(cmds: impl Fn(&str) -> Vec<Vec<String>>) -> Result<(), String> {
        let list = services();
        if list.is_empty() {
            return Err(crate::i18n::tr("Не нашлось ни одного сетевого подключения", "No network connections found").into());
        }
        let mut ok = false;
        let mut last_err = String::new();
        for svc in &list {
            let res = cmds(svc)
                .iter()
                .try_for_each(|c| run(&c.iter().map(String::as_str).collect::<Vec<_>>()));
            match res {
                Ok(()) => ok = true,
                Err(e) => last_err = e,
            }
        }
        if ok {
            Ok(())
        } else {
            Err(format!("{}: {last_err}", crate::i18n::tr("macOS не дала изменить системный прокси", "macOS did not allow changing the system proxy")))
        }
    }

    pub fn set_proxy(port: u16) -> Result<(), String> {
        let port = port.to_string();
        for_each_service(|svc| {
            let s = svc.to_string();
            let p = port.clone();
            let mut bypass = vec!["-setproxybypassdomains".to_string(), s.clone()];
            bypass.extend(
                ["localhost", "127.0.0.1", "*.local", "169.254/16", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]
                    .map(String::from),
            );
            vec![
                vec!["-setwebproxy".into(), s.clone(), "127.0.0.1".into(), p.clone()],
                vec!["-setsecurewebproxy".into(), s.clone(), "127.0.0.1".into(), p.clone()],
                vec!["-setsocksfirewallproxy".into(), s, "127.0.0.1".into(), p],
                bypass,
            ]
        })
    }

    pub fn clear_proxy() -> Result<(), String> {
        for_each_service(|svc| {
            ["-setwebproxystate", "-setsecurewebproxystate", "-setsocksfirewallproxystate"]
                .iter()
                .map(|cmd| vec![cmd.to_string(), svc.to_string(), "off".into()])
                .collect()
        })
    }
}

pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        is_elevated::is_elevated()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

const INET_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
const BYPASS: &str = "localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.2*;172.30.*;172.31.*;192.168.*;<local>";

pub fn set_system_proxy(port: u16) -> Result<(), String> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(INET_KEY)
            .map_err(|e| format!("{}: {e}", crate::i18n::tr("Не удалось открыть настройки прокси", "Could not open proxy settings")))?;
        key.set_value("ProxyServer", &format!("127.0.0.1:{port}"))
            .map_err(|e| e.to_string())?;
        key.set_value("ProxyOverride", &BYPASS.to_string())
            .map_err(|e| e.to_string())?;
        key.set_value("ProxyEnable", &1u32).map_err(|e| e.to_string())?;
        win::refresh_inet();
    }
    #[cfg(target_os = "macos")]
    mac::set_proxy(port)?;
    #[cfg(not(windows))]
    let _ = (port, INET_KEY, BYPASS);
    Ok(())
}

pub fn clear_system_proxy() -> Result<(), String> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(INET_KEY)
            .map_err(|e| e.to_string())?;
        key.set_value("ProxyEnable", &0u32).map_err(|e| e.to_string())?;
        win::refresh_inet();
    }
    #[cfg(target_os = "macos")]
    mac::clear_proxy()?;
    Ok(())
}

#[cfg(windows)]
pub fn launch_tun_helper(port: u16, client: &str, server: &str) -> std::io::Result<bool> {
    let exe = std::env::current_exe()?;
    Ok(win::run_elevated(&exe, &format!("--tun-helper {port} {client} {server}")))
}

/// Программы, у которых есть окно - их пользователь и узнает в списке.
pub fn list_processes() -> Vec<ProcInfo> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; \
            Get-Process | Where-Object { $_.MainWindowTitle -ne '' } | \
            Select-Object ProcessName, Path, Description | ConvertTo-Json -Compress";
        let out = match std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(o) => o,
            Err(_) => return vec![],
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let value: serde_json::Value = match serde_json::from_str(text.trim()) {
            Ok(v) => v,
            Err(_) => return vec![],
        };
        let items = match value {
            serde_json::Value::Array(a) => a,
            other => vec![other],
        };
        let mut result: Vec<ProcInfo> = vec![];
        for item in items {
            let pname = item["ProcessName"].as_str().unwrap_or_default();
            if pname.is_empty() || pname.eq_ignore_ascii_case("ShredingerBox") {
                continue;
            }
            let exe = item["Path"]
                .as_str()
                .and_then(|p| std::path::Path::new(p).file_name())
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("{pname}.exe"));
            let name = item["Description"]
                .as_str()
                .filter(|d| !d.trim().is_empty())
                .unwrap_or(pname)
                .to_string();
            if !result.iter().any(|r| r.exe.eq_ignore_ascii_case(&exe)) {
                result.push(ProcInfo { name, exe });
            }
        }
        result.sort_by_key(|p| p.name.to_lowercase());
        result
    }
    #[cfg(not(windows))]
    {
        vec![]
    }
}

/// В 0.4-dev клиент регистрировал схему shredingerbox:// - убираем её из реестра.
pub fn remove_legacy_url_scheme() {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(r"Software\Classes\shredingerbox");
    }
}

// ---------- одна копия программы ----------

#[cfg(windows)]
mod single {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attrs: *mut c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
        fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    const ERROR_ALREADY_EXISTS: u32 = 183;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// true - мы единственная копия (мьютекс остаётся открытым до выхода из программы).
    pub fn try_acquire() -> bool {
        let name = wide("Local\\ShredingerBox-single-instance");
        unsafe {
            let h = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
            let err = GetLastError();
            if h.is_null() {
                // Нет доступа: мьютекс создала копия с правами администратора.
                return false;
            }
            if err == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return false;
            }
            true
        }
    }

    pub fn focus_existing() {
        let title = wide("ShredingerBox");
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if !hwnd.is_null() {
                ShowWindow(hwnd, 5); // SW_SHOW
                ShowWindow(hwnd, 9); // SW_RESTORE
                SetForegroundWindow(hwnd);
            }
        }
    }
}

/// Занять «место» единственной копии. `wait_ms` > 0 - подождать, пока старая копия
/// закроется (нужно при перезапуске с правами и при автозапуске).
pub fn acquire_single_instance(wait_ms: u64) -> bool {
    #[cfg(windows)]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        loop {
            if single::try_acquire() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = wait_ms;
        true
    }
}

/// Показать окно уже запущенной копии.
pub fn focus_existing_instance() {
    #[cfg(windows)]
    single::focus_existing();
}

// ---------- автозапуск через планировщик задач ----------
//

const TASK_NAME: &str = "ShredingerBox";

#[cfg(windows)]
pub fn system_exe(name: &str) -> Result<std::path::PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = [0u16; 32768];
    let len = unsafe { windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() { return Err(std::io::Error::last_os_error().to_string()); }
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])).join(name))
}

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn legacy_autostart() -> bool {
    use std::os::windows::process::CommandExt;
    let Ok(tool) = system_exe("schtasks.exe") else { return false };
    let Ok(result) = std::process::Command::new(tool).args(["/Query", "/TN", TASK_NAME, "/XML"]).creation_flags(0x08000000).output() else { return false };
    if !result.status.success() { return false; }
    let xml = if result.stdout.contains(&0) {
        String::from_utf16_lossy(&result.stdout.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>())
    } else { String::from_utf8_lossy(&result.stdout).into_owned() };
    let account = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
    let owner = xml.split("<UserId>").nth(1).and_then(|v| v.split("</UserId>").next()).unwrap_or_default();
    if owner.eq_ignore_ascii_case(&account) { return true; }
    if !owner.starts_with("S-1-") { return false; }
    let Ok(whoami) = system_exe("whoami.exe") else { return false };
    std::process::Command::new(whoami).args(["/user", "/fo", "csv", "/nh"]).creation_flags(0x08000000).output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).split('"').any(|v| v == owner))
}

pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN_KEY).and_then(|k| k.get_value::<String, _>(TASK_NAME)).is_ok() || legacy_autostart()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = TASK_NAME;
        mac_autostart::plist_path().is_some_and(|p| p.exists())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = TASK_NAME;
        false
    }
}

/// Автозапуск на macOS: LaunchAgent в ~/Library/LaunchAgents, запускается при входе в систему.
#[cfg(target_os = "macos")]
mod mac_autostart {
    use std::path::PathBuf;

    const LABEL: &str = "org.shredingerbox.app";

    pub fn plist_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    pub fn set(enable: bool) -> Result<(), String> {
        use crate::i18n::tr;
        let path = plist_path().ok_or("HOME not set")?;
        if !enable {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_str = exe.to_string_lossy();
        // Из образа DMG или из «карантинной» копии macOS приложение после перезагрузки не найдётся.
        if exe_str.starts_with("/Volumes/") || exe_str.contains("/AppTranslocation/") {
            return Err(tr(
                "Сначала перетащи ShredingerBox в «Программы» и запусти оттуда - иначе после перезагрузки он не найдётся",
                "Move ShredingerBox to Applications and start it from there first - otherwise it won't be found after a restart",
            )
            .into());
        }
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string><string>--autostart</string></array>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
            exe = xml_escape(&exe_str)
        );
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, plist).map_err(|e| e.to_string())
    }
}

/// Включить или выключить автозапуск. Без прав администратора Windows покажет UAC один раз.
pub fn set_autostart(enable: bool, data_dir: &std::path::Path) -> Result<bool, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        let _ = data_dir;
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
        if !enable && legacy_autostart() {
            let tool = system_exe("schtasks.exe")?;
            let deleted = std::process::Command::new(&tool).args(["/Delete", "/F", "/TN", TASK_NAME])
                .creation_flags(0x08000000).output().is_ok_and(|o| o.status.success());
            if !deleted {
                if !win::run_elevated(&tool, &format!("/Delete /F /TN {TASK_NAME}")) {
                    return Err(crate::i18n::tr("Отключение автозапуска отменено", "Startup change cancelled").into());
                }
                for _ in 0..40 {
                    if !legacy_autostart() { break; }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        if enable {
            if !legacy_autostart() {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                key.set_value(TASK_NAME, &format!("\"{}\" --autostart", exe.display())).map_err(|e| e.to_string())?;
            }
        } else if let Err(e) = key.delete_value(TASK_NAME) {
            if e.kind() != std::io::ErrorKind::NotFound { return Err(e.to_string()); }
        }
        Ok(autostart_enabled())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = data_dir;
        mac_autostart::set(enable)?;
        Ok(autostart_enabled())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (enable, data_dir);
        Err(crate::i18n::tr("Автозапуск пока есть только в Windows и macOS", "Autostart is only available on Windows and macOS").into())
    }
}


/// Открыть папку в проводнике или ссылку в браузере.
pub fn open_folder(path: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(path.as_ref())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}
