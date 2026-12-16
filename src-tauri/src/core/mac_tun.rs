use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// Строка в одинарных кавычках для sh.
fn sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Строка для AppleScript в двойных кавычках.
fn applescript(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Показывает окно пароля администратора и запускает ядро от root.
/// Возвращает, когда ядро стартовало, или ошибку, если пароль не ввели.
pub async fn spawn(cfg: &str, data_dir: &Path) -> Result<Child, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let sing_box = exe
        .parent()
        .ok_or(crate::i18n::tr(
            "Не найдена папка программы",
            "Program folder not found",
        ))?
        .join("sing-box");
    // У ядра от root своя рабочая папка: его cache.db принадлежит root,
    // и ядро в режиме «Прокси» (от пользователя) не смогло бы его открыть.
    let work = data_dir.join("tun");
    let (log, pid, stop) = (
        data_dir.join("tun.log"),
        data_dir.join("tun.pid"),
        data_dir.join("tun.stop"),
    );
    let _ = std::fs::remove_file(&stop);
    let _ = std::fs::remove_file(&pid);
    let p = |x: &Path| sh(&x.to_string_lossy());
    let script = format!(
        "mkdir -p {work}; {sb} run --disable-color -c {cfg} -D {work} > {log} 2>&1 & core=$!; echo $core > {pid}; \
         while kill -0 $core 2>/dev/null; do \
         if [ -e {stop} ] || ! kill -0 {app} 2>/dev/null; then kill $core; fi; sleep 1; done; \
         rm -f {pid} {stop}",
        work = p(&work),
        sb = p(&sing_box),
        cfg = sh(cfg),
        log = p(&log),
        pid = p(&pid),
        stop = p(&stop),
        app = std::process::id(),
    );
    let mut child = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(format!(
            "do shell script {} with administrator privileges",
            applescript(&script)
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "{}: {e}",
                crate::i18n::tr(
                    "Не удалось запросить права администратора",
                    "Could not request administrator rights"
                )
            )
        })?;
    // Ждём, пока введут пароль и ядро запишет свой pid, или пока osascript не завершится.
    for _ in 0..1500 {
        if pid.exists() {
            return Ok(child);
        }
        if let Ok(Some(_)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            if err.contains("-128") {
                return Err(crate::i18n::tr(
                    "Подключение отменено: для TUN macOS спрашивает пароль администратора. Без пароля работает режим «Прокси».",
                    "Connection cancelled: macOS asks for the administrator password for TUN. Proxy mode works without it.",
                )
                .into());
            }
            let last = std::fs::read_to_string(&log).unwrap_or_default();
            let last = last.lines().last().unwrap_or(err.trim()).to_string();
            return Err(format!(
                "{}: {last}",
                crate::i18n::tr("Ядро не запустилось", "The core did not start")
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(crate::i18n::tr(
        "Пароль администратора так и не ввели - подключение отменено",
        "The administrator password was not entered - connection cancelled",
    )
    .into())
}

/// Читает tun.log для окна логов и замечает, когда ядро остановилось само.
pub fn watch(app: AppHandle, generation: u64, data_dir: PathBuf) {
    std::thread::spawn(move || {
        let log = data_dir.join("tun.log");
        let mut pos = 0u64;
        let mut last = String::new();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let state = app.state::<crate::AppState>();
            if let Ok(mut f) = std::fs::File::open(&log) {
                let mut text = String::new();
                if f.seek(SeekFrom::Start(pos)).is_ok() && f.read_to_string(&mut text).is_ok() {
                    pos += text.len() as u64;
                    for line in text.lines().filter(|l| !l.trim().is_empty()) {
                        last = line.to_string();
                        state.core.push_log(line.to_string());
                    }
                }
            }
            if state.core.generation() != generation {
                break;
            }
            let exited = state
                .core
                .root
                .lock()
                .unwrap()
                .as_mut()
                .map_or(true, |r| matches!(r.child.try_wait(), Ok(Some(_))));
            if exited {
                if state.core.finish_if_current(generation) {
                    crate::update_indicators(&app);
                    let _ = app.emit(
                        "core-exit",
                        serde_json::json!({ "code": null, "last": last }),
                    );
                }
                break;
            }
        }
    });
}
