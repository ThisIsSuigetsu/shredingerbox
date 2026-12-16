//! Запуск и остановка ядра sing-box (sidecar), сбор его логов.

use crate::config::{self, CoreParams};
use crate::i18n::tr;
use crate::links;
use crate::settings::{Mode, Settings};
#[cfg(windows)]
use crate::system;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

const MAX_LOG_LINES: usize = 500;

#[cfg(windows)]
pub(crate) mod windows_tun;

/// Тег сервера в конфиге sing-box.
pub fn server_tag(id: &str) -> String {
    format!("srv-{id}")
}

/// Ядро, запущенное от root (TUN на macOS): сам процесс osascript и папка с его файлами.
/// Убить root-процесс отсюда нельзя - его просят выключиться файлом tun.stop.
struct RootCore {
    child: std::process::Child,
    dir: PathBuf,
}

pub struct Core {
    child: Mutex<Option<CommandChild>>,
    #[cfg(windows)]
    windows_tun: Mutex<Option<windows_tun::Session>>,
    cleanup: Mutex<()>,
    root: Mutex<Option<RootCore>>,
    /// Номер запуска: чтобы событие «процесс завершился» от старого запуска
    /// не сбросило состояние нового (при переподключении).
    generation: AtomicU64,
    mode: Mutex<Option<Mode>>,
    proxy: Mutex<Option<crate::proxy::Proxy>>,
    /// Когда в последний раз остановился TUN: Windows нужно время, чтобы удалить адаптер.
    tun_stopped_at: Mutex<Option<Instant>>,
    logs: Mutex<VecDeque<String>>,
    pub api_port: u16,
    pub secret: String,
}

impl Core {
    pub fn new() -> Self {
        use rand::Rng;
        let secret: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(24)
            .map(char::from)
            .collect();
        Self {
            child: Mutex::new(None),
            #[cfg(windows)]
            windows_tun: Mutex::new(None),
            cleanup: Mutex::new(()),
            root: Mutex::new(None),
            generation: AtomicU64::new(0),
            mode: Mutex::new(None),
            proxy: Mutex::new(None),
            tun_stopped_at: Mutex::new(None),
            logs: Mutex::new(VecDeque::new()),
            api_port: 9097,
            secret,
        }
    }

    pub fn running_mode(&self) -> Option<Mode> {
        *self.mode.lock().unwrap()
    }

    /// Номер текущего запуска ядра: растёт при каждом старте и остановке.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn is_running(&self) -> bool {
        #[cfg(windows)]
        if self.windows_tun.lock().unwrap().is_some() { return self.running_mode() == Some(Mode::Tun); }
        self.child.lock().unwrap().is_some() || self.root.lock().unwrap().is_some()
    }

    pub fn logs(&self) -> Vec<String> {
        self.logs.lock().unwrap().iter().cloned().collect()
    }

    fn push_log(&self, line: String) {
        let mut logs = self.logs.lock().unwrap();
        if logs.len() >= MAX_LOG_LINES {
            logs.pop_front();
        }
        logs.push_back(line);
    }

    fn render_config(settings: &Settings, params: &CoreParams) -> Result<String, String> {
        let server = settings
            .selected_server()
            .ok_or(tr("Сначала добавь сервер или подписку", "Add a server or a subscription first"))?;
        // В конфиг идут все серверы: так их можно переключать и пинговать без перезапуска.
        // Сломанная ссылка у невыбранного сервера просто пропускается.
        let mut outbounds = vec![];
        for srv in &settings.servers {
            match links::parse(&srv.link) {
                Ok(p) => outbounds.push((server_tag(&srv.id), p.outbound)),
                Err(e) if srv.id == server.id => return Err(e),
                Err(_) => {}
            }
        }
        let cfg = config::build(
            settings,
            &outbounds,
            &server_tag(&server.id),
            params,
        );
        serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())
    }

    pub fn preview(&self, settings: &Settings) -> Result<String, String> {
        Self::render_config(settings, &CoreParams { api_port: self.api_port, secret: self.secret.clone() })
    }

    pub async fn stop_async(app: &AppHandle) -> Result<(), String> {
        let handle = app.clone();
        tauri::async_runtime::spawn_blocking(move || handle.state::<crate::AppState>().core.stop())
            .await.map_err(|e| e.to_string())
    }

    pub async fn start(&self, app: &AppHandle, settings: &Settings, data_dir: &Path, _allow_windows_prompt: bool) -> Result<(), String> {
        if settings.mode == Mode::Tun && !crate::settings::TUN_AVAILABLE {
            return Err(tr("Режим TUN недоступен на этой системе", "TUN mode is unavailable").into());
        }
        let text = self.preview(settings)?;
        let folder = data_dir.to_owned();
        let candidate = tauri::async_runtime::spawn_blocking(move || -> std::io::Result<_> {
            use std::io::Write;
            std::fs::create_dir_all(&folder)?;
            let mut file = tempfile::Builder::new().suffix(".json").tempfile_in(folder)?;
            file.write_all(text.as_bytes())?;
            Ok(file.into_temp_path())
        }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        let cfg_path = candidate.to_string_lossy().to_string();
        let dir = data_dir.to_string_lossy().to_string();

        // Сначала просим ядро проверить конфиг - так ошибка будет понятной.
        let check = app
            .shell()
            .sidecar("sing-box")
            .map_err(|e| format!("{}: {e}", tr("Не найдено ядро sing-box", "sing-box core not found")))?
            .args(["check", "--disable-color", "-c", cfg_path.as_str(), "-D", dir.as_str()])
            .output()
            .await
            .map_err(|e| format!("{}: {e}", tr("Не удалось запустить ядро", "Could not start the core")))?;
        if !check.status.success() {
            let err = String::from_utf8_lossy(&check.stderr);
            return Err(format!("{}: {}", tr("Ядро отклонило конфиг", "The core rejected the config"), err.trim()));
        }

        Self::stop_async(app).await?;
        #[cfg(windows)]
        let generation = self.generation();

        // Если TUN только что остановился, ждём, пока Windows удалит старый адаптер,
        // иначе новый не создастся («configure tun interface: file not found»).
        if settings.mode == Mode::Tun {
            let stopped_at = *self.tun_stopped_at.lock().unwrap();
            if let Some(t) = stopped_at {
                let wait = Duration::from_millis(2000).saturating_sub(t.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            }
        }

        let path = data_dir.join("config.json");
        candidate.persist(&path).map_err(|e| e.to_string())?;
        let cfg_path = path.to_string_lossy().to_string();

        #[cfg(windows)]
        if settings.mode == Mode::Tun && !system::is_elevated() {
            return windows_tun::start(app, self, settings, generation, _allow_windows_prompt).await;
        }
        #[cfg(target_os = "macos")]
        if settings.mode == Mode::Tun {
            let child = mac_tun::spawn(&cfg_path, data_dir).await?;
            let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            *self.root.lock().unwrap() = Some(RootCore { child, dir: data_dir.to_path_buf() });
            *self.mode.lock().unwrap() = Some(settings.mode);
            mac_tun::watch(app.clone(), gen, data_dir.to_path_buf());
            crate::traffic::spawn_counter(app.clone(), gen, self.api_port, self.secret.clone());
            return self.wait_ready(gen).await;
        }

        let (mut rx, child) = app
            .shell()
            .sidecar("sing-box")
            .map_err(|e| format!("{}: {e}", tr("Не найдено ядро sing-box", "sing-box core not found")))?
            .args(["run", "--disable-color", "-c", cfg_path.as_str(), "-D", dir.as_str()])
            .spawn()
            .map_err(|e| format!("{}: {e}", tr("Не удалось запустить ядро", "Could not start the core")))?;

        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self.child.lock().unwrap() = Some(child);
        *self.mode.lock().unwrap() = Some(settings.mode);

        let app2 = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut last_line = String::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    CommandEvent::Stdout(bytes) | CommandEvent::Stderr(bytes) => {
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        for line in text.lines().filter(|l| !l.trim().is_empty()) {
                            last_line = line.to_string();
                            let state = app2.state::<crate::AppState>();
                            state.core.push_log(line.to_string());
                        }
                    }
                    CommandEvent::Terminated(payload) => {
                        let state = app2.state::<crate::AppState>();
                        if state.core.finish_if_current(gen) {
                            // Ядро упало само - иконки меняем сразу, даже если окно спрятано.
                            crate::update_indicators(&app2);
                            let _ = app2.emit(
                                "core-exit",
                                serde_json::json!({ "code": payload.code, "last": last_line }),
                            );
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });
        self.wait_ready(gen).await?;
        if settings.mode == Mode::Proxy {
            // Без системного прокси трафик в ядро не пойдёт - тогда и ядро не держим.
            let port = settings.advanced.mixed_port;
            let installed = tauri::async_runtime::spawn_blocking(move || crate::proxy::Proxy::install(port))
                .await.map_err(|e| e.to_string()).and_then(|result| result);
            match installed {
                Ok(proxy) => {
                    let mut slot = self.proxy.lock().unwrap();
                    if self.generation() != gen { return Err(tr("Ядро остановилось", "Core stopped").into()); }
                    *slot = Some(proxy);
                }
                Err(e) => {
                    self.stop();
                    return Err(e);
                }
            }
        }

        crate::traffic::spawn_counter(app.clone(), gen, self.api_port, self.secret.clone());
        Ok(())
    }

    async fn wait_ready(&self, generation: u64) -> Result<(), String> {
        let client = crate::api_client().ok_or("HTTP client unavailable")?;
        let url = format!("http://127.0.0.1:{}/version", self.api_port);
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.generation() == generation && Instant::now() < deadline {
            if client.get(&url).bearer_auth(&self.secret).timeout(Duration::from_millis(500))
                .send().await.is_ok_and(|r| r.status().is_success()) && self.generation() == generation {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if self.generation() == generation { self.stop(); }
        Err(tr("Ядро не запустилось", "Core startup failed").into())
    }

    fn finish_if_current(&self, generation: u64) -> bool {
        let _cleanup = self.cleanup.lock().unwrap();
        if self.generation() != generation { return false; }
        self.mark_stopped();
        true
    }

    /// Сбросить состояние после остановки процесса (без убийства - он уже мёртв).
    fn mark_stopped(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.child.lock().unwrap().take();
        self.root.lock().unwrap().take();
        let was_tun = self.mode.lock().unwrap().take() == Some(Mode::Tun);
        if was_tun {
            *self.tun_stopped_at.lock().unwrap() = Some(Instant::now());
        }
        let proxy = self.proxy.lock().unwrap().take();
        drop(proxy);
    }

    pub fn stop(&self) {
        let _cleanup = self.cleanup.lock().unwrap();
        // Новый номер запуска: событие Terminated от убитого процесса будет проигнорировано.
        self.generation.fetch_add(1, Ordering::SeqCst);
        #[cfg(windows)]
        {
            let session = self.windows_tun.lock().unwrap().take();
            if let Some(session) = session { session.stop(); }
        }
        if let Some(child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
        }
        if let Some(mut root) = self.root.lock().unwrap().take() {
            // Сторож в root-скрипте раз в секунду проверяет этот файл и гасит ядро.
            let _ = std::fs::write(root.dir.join("tun.stop"), b"");
            for _ in 0..40 {
                if matches!(root.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        self.mark_stopped();
    }
}

/// TUN на macOS: ядро работает от root, пока жив клиент и нет файла tun.stop.
#[cfg(target_os = "macos")]
mod mac_tun;
