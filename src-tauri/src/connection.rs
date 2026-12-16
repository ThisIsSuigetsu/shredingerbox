use super::*;

impl AppState {
    // Callers hold changes across snapshot, switch and persistence.
    pub(super) async fn apply(&self, app: &AppHandle, next: &Settings) -> Result<(), String> {
        self.commit(app, next, None).await
    }

    async fn commit(
        &self,
        app: &AppHandle,
        next: &Settings,
        tag: Option<&str>,
    ) -> Result<(), String> {
        let previous = self.snapshot();
        if previous == *next {
            return Ok(());
        }
        if !self.core.is_running() || !affects_core(&previous, next) {
            return self.store(next.clone()).await;
        }
        let generation = self.core.generation();
        let switched = match tag {
            Some(tag) => clash_select(self.core.api_port, &self.core.secret, tag).await,
            None => false,
        };
        let mut result = async {
            if next.servers.is_empty() {
                core::Core::stop_async(app).await?;
            } else if !switched {
                self.core.start(app, next, &self.data_dir, true).await?;
            }
            self.store(next.clone()).await
        }
        .await;
        if let Err(error) = &result {
            // A rejected preflight leaves the original process untouched.
            if switched || generation != self.core.generation() {
                if let Err(rollback) = self.core.start(app, &previous, &self.data_dir, true).await {
                    result = Err(format!(
                        "{error}. {}: {rollback}",
                        tr("Не удалось восстановить VPN", "Could not restore VPN")
                    ));
                }
            }
        }
        update_indicators(app);
        if generation != self.core.generation() {
            let _ = app.emit("connection-changed", self.status());
        }
        result
    }
}

pub(super) fn affects_core(old: &Settings, new: &Settings) -> bool {
    let strip = |s: &Settings| {
        let mut s = s.clone();
        s.general = Default::default();
        s.reminder = Default::default();
        s.seen_version = None;
        s.advanced.enabled = false;
        s.advanced.subs_refresh_hours = 0;
        s.advanced.sub_user_agent.clear();
        s.subscriptions.clear();
        s
    };
    strip(old) != strip(new)
}

#[tauri::command]
pub(super) async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<(Settings, Status), String> {
    let _change = state.changes.lock().await;
    let mut next = settings;
    // The catalog belongs to the subscription and selection commands.
    let current = state.snapshot();
    next.servers = current.servers;
    next.subscriptions = current.subscriptions;
    next.selected = current.selected;
    next.auto_server = current.auto_server;
    state.apply(&app, &next).await?;
    Ok((next, state.status()))
}

#[tauri::command]
pub(super) async fn connect(
    app: AppHandle,
    state: State<'_, AppState>,
    at_login: Option<bool>,
) -> Result<Status, String> {
    let _change = state.changes.lock().await;
    let s = state.snapshot();
    let started = state
        .core
        .start(&app, &s, &state.data_dir, !at_login.unwrap_or(false))
        .await;
    update_indicators(&app);
    started?;
    Ok(state.status())
}

#[tauri::command]
pub(super) async fn disconnect(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Status, String> {
    let _change = state.changes.lock().await;
    core::Core::stop_async(&app).await?;
    update_indicators(&app);
    Ok(state.status())
}

#[tauri::command]
pub(super) fn get_status(state: State<AppState>) -> Status {
    state.status()
}

/// Выбрать сервер. Если VPN включён - переключаем прямо в ядре, без перезапуска и пересоздания TUN.
#[tauri::command]
pub(super) async fn select_server(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<Status, String> {
    let _change = state.changes.lock().await;
    let mut s = state.snapshot();
    let tag = if id == config::AUTO_TAG {
        s.auto_server = true;
        config::AUTO_TAG.to_string()
    } else {
        if !s.servers.iter().any(|srv| srv.id == id) {
            return Err(tr("Сервер не найден", "Server not found").into());
        }
        s.auto_server = false;
        s.selected = Some(id.clone());
        core::server_tag(&id)
    };
    state.commit(&app, &s, Some(&tag)).await?;
    Ok(state.status())
}

/// Какой сервер сейчас выбрал «Авто» (id), если VPN включён.
#[tauri::command]
pub(super) async fn auto_current(state: State<'_, AppState>) -> Result<Option<String>, String> {
    if !state.core.is_running() {
        return Ok(None);
    }
    let url = format!(
        "http://127.0.0.1:{}/proxies/{}",
        state.core.api_port,
        config::AUTO_TAG
    );
    let Some(client) = api_client() else {
        return Ok(None);
    };
    let Ok(resp) = client.get(url).bearer_auth(&state.core.secret).send().await else {
        return Ok(None);
    };
    let Ok(text) = resp.text().await else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    Ok(value["now"]
        .as_str()
        .and_then(|t| t.strip_prefix("srv-"))
        .map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_profiles_pass_the_bundled_core_check() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("sing-box{}", std::env::consts::EXE_SUFFIX));
        let mut settings = Settings::default();
        settings.servers.push(Server {
            id: "local".into(),
            name: "test".into(),
            link: "hy2://password@example.org:443#First".into(),
            subscription: None,
        });
        settings.normalize_selection();
        let core = core::Core::new();
        for mode in [Mode::Tun, Mode::Proxy] {
            settings.mode = mode;
            let path = dir.path().join("candidate.json");
            let config = core.preview(&settings).unwrap();
            settings::atomic_write(&path, config.as_bytes()).unwrap();
            let output = std::process::Command::new(&binary)
                .args(["check", "--disable-color", "-c"])
                .arg(path)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
