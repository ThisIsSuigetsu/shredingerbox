use super::*;

/// Что пришло по ссылке подписки: ключи, трафик и срок, название от панели.
struct Fetched {
    links: Vec<String>,
    info: Option<settings::SubInfo>,
    title: Option<String>,
}

/// «upload=1; download=2; total=3; expire=1700000000» → трафик и срок подписки.
pub(super) fn parse_userinfo(header: &str) -> Option<settings::SubInfo> {
    let mut info = settings::SubInfo::default();
    let mut any = false;
    for part in header.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let Ok(n) = v.trim().parse::<f64>() else {
            continue;
        };
        let n = n.max(0.0) as u64;
        any = true;
        match k.trim().to_ascii_lowercase().as_str() {
            "upload" => info.upload = n,
            "download" => info.download = n,
            "total" => info.total = n,
            "expire" => info.expire = (n > 0).then_some(n),
            _ => {}
        }
    }
    any.then_some(info)
}

/// Заголовок profile-title: «base64:…» или обычный текст.
pub(super) fn parse_title(header: &str) -> Option<String> {
    use base64::Engine;
    let raw = header.trim();
    let text = match raw.strip_prefix("base64:") {
        Some(b) => String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(b.trim())
                .ok()?,
        )
        .ok()?,
        None => raw.to_string(),
    };
    let text: String = text.trim().chars().take(60).collect();
    (!text.is_empty()).then_some(text)
}

/// Название по умолчанию - его можно заменить названием от панели.
fn default_sub_name(name: &str) -> bool {
    name == "Подписка" || name == "Subscription"
}

/// Записать в подписку свежие трафик, срок, название и время обновления.
fn apply_fetched(s: &mut Settings, url: &str, f: &Fetched) {
    if let Some(sub) = s.subscriptions.iter_mut().find(|sub| sub.url == url) {
        sub.updated = Some(now_secs());
        sub.info = f.info.clone();
        if let Some(title) = &f.title {
            if default_sub_name(&sub.name) {
                sub.name = title.clone();
            }
        }
    }
}

async fn fetch_subscription(url: &str, user_agent: &str) -> Result<Fetched, String> {
    let ua = if user_agent.trim().is_empty() {
        format!("ShredingerBox/{}", env!("CARGO_PKG_VERSION"))
    } else {
        user_agent.trim().to_string()
    };
    let client = reqwest::Client::builder()
        .user_agent(ua)
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| {
            format!(
                "{}: {e}",
                tr("Подписка не загрузилась", "Subscription failed to load")
            )
        })?
        .error_for_status()
        .map_err(|e| {
            format!(
                "{}: {e}",
                tr(
                    "Сервер подписки ответил ошибкой",
                    "Subscription server returned an error"
                )
            )
        })?;
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let info = header("subscription-userinfo")
        .as_deref()
        .and_then(parse_userinfo);
    let title = header("profile-title").as_deref().and_then(parse_title);
    let body = resp.text().await.map_err(|e| e.to_string())?;
    let links = links::parse_subscription_body(&body);
    if !links.iter().any(|link| links::parse(link).is_ok()) {
        return Err(tr(
            "В подписке не нашлось ни одного поддерживаемого сервера",
            "The subscription has no supported servers",
        )
        .into());
    }
    Ok(Fetched { links, info, title })
}

/// Заменить серверы одной подписки свежим списком.
/// Сервер с тем же ключом сохраняет id - на нём держится счётчик трафика за месяц.
fn merge_subscription(s: &mut Settings, url: &str, links_list: Vec<String>) {
    let insert_at = s
        .servers
        .iter()
        .position(|srv| srv.subscription.as_deref() == Some(url))
        .unwrap_or(s.servers.len());
    let mut old_ids: std::collections::HashMap<String, String> = s
        .servers
        .iter()
        .filter(|srv| srv.subscription.as_deref() == Some(url))
        .map(|srv| (srv.link.clone(), srv.id.clone()))
        .collect();
    let mut group = Vec::new();
    for link in links_list {
        if let Ok(p) = links::parse(&link) {
            group.push(Server {
                id: old_ids.remove(&link).unwrap_or_else(new_id),
                name: p.name,
                link,
                subscription: Some(url.to_string()),
            });
        }
    }
    if group.is_empty() {
        return;
    }
    s.servers
        .retain(|srv| srv.subscription.as_deref() != Some(url));
    s.servers.splice(insert_at..insert_at, group);
    s.normalize_selection();
}

#[tauri::command]
pub(super) async fn add_from_text(
    app: AppHandle,
    state: State<'_, AppState>,
    text: String,
) -> Result<Settings, String> {
    let text = text.trim().to_string();
    let fetched = if text.starts_with("http://") || text.starts_with("https://") {
        Some(fetch_subscription(&text, &state.snapshot().advanced.sub_user_agent).await?)
    } else {
        None
    };
    let _change = state.changes.lock().await;
    let mut s = state.snapshot();
    if let Some(fetched) = fetched {
        if !s.subscriptions.iter().any(|sub| sub.url == text) {
            s.subscriptions.push(Subscription {
                url: text.clone(),
                name: tr("Подписка", "Subscription").into(),
                updated: None,
                info: None,
            });
        }
        apply_fetched(&mut s, &text, &fetched);
        merge_subscription(&mut s, &text, fetched.links);
    } else {
        let mut added = 0;
        let mut first_err = None;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            match links::parse(line) {
                Ok(p) => {
                    let id = new_id();
                    if s.selected.is_none() {
                        s.selected = Some(id.clone());
                    }
                    s.servers.push(Server {
                        id,
                        name: p.name,
                        link: line.to_string(),
                        subscription: None,
                    });
                    added += 1;
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if added == 0 {
            return Err(first_err.unwrap_or_else(|| {
                tr(
                    "Вставь ключ или ссылку на подписку",
                    "Paste a key or a subscription link",
                )
                .into()
            }));
        }
    }
    if s.selected.is_none() {
        s.selected = s.servers.first().map(|srv| srv.id.clone());
    }
    state.apply(&app, &s).await?;
    Ok(s)
}

/// Обновить все подписки. Одна сломанная подписка не мешает остальным; ошибка - только
/// если не обновилась ни одна. Если серверы поменялись, а VPN включён, ядро перезапускается.
#[tauri::command]
pub(super) async fn refresh_subscriptions(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Settings, String> {
    let _refresh = state.refreshing.lock().await;
    let old = state.snapshot();
    let mut updates = Vec::new();
    let mut first_err = None;
    for sub in &old.subscriptions {
        match fetch_subscription(&sub.url, &old.advanced.sub_user_agent).await {
            Ok(fetched) => updates.push((sub.url.clone(), fetched)),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    if updates.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    let _change = state.changes.lock().await;
    let mut current = state.snapshot();
    merge_updates(&mut current, &old, updates);
    state.apply(&app, &current).await?;
    Ok(current)
}

fn merge_updates(current: &mut Settings, old: &Settings, updates: Vec<(String, Fetched)>) {
    for (url, fetched) in updates {
        if !current.subscriptions.iter().any(|sub| sub.url == url) {
            continue;
        }
        let belongs = |s: &&Server| s.subscription.as_deref() == Some(&url);
        // Ignore an outdated download if the user changed this group meanwhile.
        if !old
            .servers
            .iter()
            .filter(belongs)
            .eq(current.servers.iter().filter(belongs))
        {
            continue;
        }
        apply_fetched(current, &url, &fetched);
        merge_subscription(current, &url, fetched.links);
    }
    current.normalize_selection();
}

#[tauri::command]
pub(super) async fn remove_server(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<Settings, String> {
    let _change = state.changes.lock().await;
    let mut s = state.snapshot();
    s.servers.retain(|srv| srv.id != id);
    s.normalize_selection();
    state.apply(&app, &s).await?;
    Ok(s)
}

#[tauri::command]
pub(super) async fn remove_subscription(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<Settings, String> {
    let _change = state.changes.lock().await;
    let mut s = state.snapshot();
    s.subscriptions.retain(|sub| sub.url != url);
    s.servers
        .retain(|srv| srv.subscription.as_deref() != Some(url.as_str()));
    s.normalize_selection();
    state.apply(&app, &s).await?;
    Ok(s)
}

/// Переименовать подписку.
#[tauri::command]
pub(super) async fn rename_subscription(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    name: String,
) -> Result<Settings, String> {
    let _change = state.changes.lock().await;
    let mut s = state.snapshot();
    let name = name.trim();
    if let Some(sub) = s.subscriptions.iter_mut().find(|sub| sub.url == url) {
        if !name.is_empty() {
            sub.name = name.chars().take(60).collect();
        }
    }
    s.normalize_selection();
    state.apply(&app, &s).await?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    const URL: &str = "https://example.org/sub";
    const KEY: &str = "hy2://password@example.org:443#First";

    fn profile() -> Settings {
        let mut settings = Settings::default();
        settings.subscriptions.push(Subscription {
            url: URL.into(),
            name: "Original".into(),
            info: None,
            updated: None,
        });
        merge_subscription(&mut settings, URL, vec![KEY.into()]);
        settings
    }

    fn download() -> Vec<(String, Fetched)> {
        vec![(
            URL.to_string(),
            Fetched {
                links: vec![KEY.into()],
                info: None,
                title: None,
            },
        )]
    }

    #[test]
    fn refresh_preserves_manual_selection_and_rules() {
        let old = profile();
        let mut current = old.clone();
        let mut manual = current.servers[0].clone();
        manual.id = "manual".into();
        manual.subscription = None;
        current.servers.push(manual);
        current.selected = Some("manual".into());
        current.rules.direct_domains.push("example.org".into());
        current.subscriptions[0].name = "Edited".into();
        let before = current.clone();
        merge_updates(&mut current, &old, download());
        assert_eq!(current.servers, before.servers);
        assert_eq!(current.selected, before.selected);
        assert_eq!(current.subscriptions[0].name, "Edited");
        assert_eq!(current.rules, before.rules);
        assert!(!connection::affects_core(&before, &current));
    }

    #[test]
    fn outstanding_refresh_cannot_resurrect_deleted_items() {
        let old = profile();
        let mut current = old.clone();
        current.servers.clear();
        current.auto_server = true;
        merge_updates(&mut current, &old, download());
        assert!(current.servers.is_empty() && current.selected.is_none() && !current.auto_server);
        current.subscriptions.clear();
        merge_updates(&mut current, &old, download());
        assert!(current.subscriptions.is_empty() && current.servers.is_empty());
    }

    #[test]
    fn removing_selected_key_uses_existing_server_in_generated_config() {
        let mut settings = profile();
        merge_subscription(
            &mut settings,
            URL,
            vec!["hy2://password@example.net:443#New".into()],
        );
        let id = settings.servers[0].id.clone();
        assert_eq!(settings.selected.as_ref(), Some(&id));
        let config = core::Core::new().preview(&settings).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert_eq!(parsed["outbounds"][0]["default"], core::server_tag(&id));
    }
}
