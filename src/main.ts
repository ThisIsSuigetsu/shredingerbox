import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open, save } from "@tauri-apps/plugin-dialog";
import { releasesBetween } from "./changelog";
import { t, setLang, resolveLang, type LangSetting } from "./i18n";
import { type Mode, type Theme, type FinalRoute, type Advanced, type Settings, type Status, type Preset, type Ping, type Proc, type ServiceCheck, type View, type AdvTab, type AppList, type SiteList, type Modal, st, root, APP_VERSION } from "./state";
import { esc, pingView, elapsed, nearestExpire, manualStats, siteStats, statsText, addLabel, ruleRows, render } from "./views";
import { refreshUsage, startTraffic, stopTraffic, refreshAuto } from "./traffic";

let toastTimer = 0;
/** Автоповторы, если Windows не успела пересоздать TUN-адаптер. */
let tunRetries = 0;

// ---------- помощники ----------

function toast(text: string, error = false) {
  st.toast = { text, error };
  window.clearTimeout(toastTimer);
  render();
  toastTimer = window.setTimeout(() => {
    st.toast = null;
    root.querySelector(".toast")?.remove();
  }, error ? 7000 : 3000);
}

const errText = (e: unknown) => (typeof e === "string" ? e : (e as Error)?.message ?? String(e));

// ---------- язык ----------

/** Язык из настроек («как в системе» - по языку Windows / macOS), и Rust переводит ошибки и трей. */
function applyLanguage() {
  const lang = resolveLang(st.settings?.general.language ?? "system");
  setLang(lang);
  invoke("set_language", { english: lang === "en" }).catch(() => {});
}

// ---------- обновления ----------

interface UpdateInfo { version: string; current: string; notes: string | null }
/** Версия, от которой пользователь отказался «Позже», - до перезапуска больше не предлагаем. */
let updateSnoozed = "";

async function checkUpdate(manual = false) {
  if (!manual && (!st.settings?.general.check_updates || st.modal)) return;
  try {
    const info = await invoke<UpdateInfo | null>("check_update");
    if (!info) { if (manual) toast(t("У тебя последняя версия")); return; }
    if (!manual && info.version === updateSnoozed) return;
    if (st.modal && !manual) return;
    st.modal = { kind: "update", version: info.version, current: info.current, notes: info.notes ?? "", busy: false, progress: 0, error: "" };
    render();
  } catch (e) {
    if (manual) toast(errText(e), true);
  }
}

// ---------- буфер обмена ----------

/** Текст из буфера, который пользователь уже отклонил, - второй раз не предлагаем. */
let clipboardDismissed = "";
let clipboardChecking = false;

async function checkClipboard() {
  if (!st.settings?.general.clipboard_offer || st.modal || clipboardChecking) return;
  clipboardChecking = true;
  try {
    const text = await invoke<string | null>("clipboard_candidate");
    if (text && text !== clipboardDismissed && !st.modal) {
      st.modal = { kind: "clipboard", text, busy: false, error: "" };
      render();
    }
  } catch { /* буфер недоступен - молча пропускаем */ }
  clipboardChecking = false;
}

let pendingSave = Promise.resolve();
function saveSettings(change: (s: Settings) => void, okText?: string) {
  pendingSave = pendingSave.then(() => applySettings(change, okText));
  return pendingSave;
}

async function applySettings(change: (s: Settings) => void, okText?: string) {
  const s: Settings = structuredClone(st.settings!);
  change(s);
  const languageChanged = s.general.language !== st.settings!.general.language;
  st.settings = s;
  if (languageChanged) applyLanguage();
  render();
  try {
    const [saved, status] = await invoke<[Settings, Status]>("save_settings", { settings: s });
    st.settings = saved;
    st.status = status;
    if (status.running && okText) toast(okText);
  } catch (e) {
    toast(errText(e), true);
    await refreshStatus();
  }
  render();
}

/** После ошибки ядро могло остановиться - берём настоящее состояние у Rust. */
async function refreshStatus() {
  try {
    const full = await invoke<{ settings: Settings; status: Status }>("get_state");
    st.settings = full.settings;
    st.status = full.status;
    applyLanguage();
  } catch { return; }
  if (!st.status.running) stopTraffic();
}

function offerTunService(intent: "connect" | "autoconnect") {
  st.modal = { kind: "tun-service", intent, waiting: false };
  render();
  const win = getCurrentWindow();
  void win.unminimize().then(() => win.show()).then(() => win.setFocus()).catch(() => {});
}

async function installTunService() {
  if (st.installingTun) return;
  const offer = st.modal?.kind === "tun-service" ? st.modal : null;
  st.installingTun = true;
  render();
  try {
    st.tunService = await invoke<boolean>("install_tun_service");
    if (!st.tunService) {
      toast(t("Открой скачанный установщик службы."));
      if (!offer) return;
      offer.waiting = true;
      render();
      while (st.modal === offer && !st.tunService) {
        await new Promise(resolve => setTimeout(resolve, 1500));
        if (st.modal !== offer) return;
        st.tunService = await invoke<boolean>("tun_service_available");
      }
    }
    if (offer && st.modal === offer) {
      st.modal = null;
      if (offer.intent === "autoconnect") await saveSettings(x => { x.general.autoconnect = true; });
      else if (!st.status?.running && st.settings?.mode === "tun") await toggleConnect();
    }
    if (st.tunService && offer?.intent !== "connect") toast(t("Служба установлена"));
  } catch (e) { toast(errText(e), true); }
  finally {
    if (offer) offer.waiting = false;
    st.installingTun = false;
    render();
  }
}

async function toggleConnect(atLogin = false, manual = false) {
  if (st.busy || !st.settings) return;
  if (!st.status?.running && st.settings.servers.length === 0) {
    st.modal = { kind: "add-server", busy: false, error: "" };
    return render();
  }
  st.busy = true;
  render();
  try {
    if (manual && !st.status?.running && st.status?.windows && st.settings.mode === "tun"
        && !localStorage.getItem("tun-service-connect-dismissed")
        && !await invoke<boolean>("tun_service_available")) {
      offerTunService("connect");
    } else if (st.status?.running) {
      st.status = await invoke<Status>("disconnect");
      stopTraffic();
    } else {
      st.status = await invoke<Status>("connect", { atLogin });
      st.connectedAt = Date.now();
      startTraffic();
    }
  } catch (e) {
    toast(errText(e), true);
  }
  st.busy = false;
  syncIndicators();
  render();
  refreshUsage();
  // Пинг выбранного сервера сразу через туннель
  if (st.status?.running) setTimeout(pingAll, 1500);
}

/** После обновления один раз показывает «Что нового». На свежей установке (серверов ещё нет) - молчит. */
async function showWhatsNew() {
  const s = st.settings!;
  if (APP_VERSION === "dev" || s.seen_version === APP_VERSION) return;
  // До 0.6.1 версия не запоминалась - старому пользователю показываем только текущую.
  const releases = s.seen_version
    ? releasesBetween(s.seen_version, APP_VERSION)
    : s.servers.length ? releasesBetween("0", APP_VERSION).slice(0, 1) : [];
  await saveSettings((x) => { x.seen_version = APP_VERSION; });
  if (releases.length && !st.modal) { st.modal = { kind: "whatsnew", releases }; render(); }
}

/** Трей и панель задач Rust обновляет сам, а тут - на всякий случай, по настоящему состоянию ядра. */
function syncIndicators() {
  invoke("sync_indicators").catch(() => {});
}

let pingSequence = 0;
async function pingAll() {
  try {
    const request = ++pingSequence;
    const list = await invoke<Ping[]>("ping_servers");
    if (request !== pingSequence) return;
    st.pings = Object.fromEntries(list.map((p: Ping) => [p.id, p]));
    const previous = st.autoNow;
    await refreshAuto();
    if (previous !== st.autoNow && st.view === "main" && !st.modal) return render();
    document.querySelectorAll<HTMLElement>("[data-ping]").forEach((el) => {
      const id = el.dataset.ping!;
      const value = pingView(id);
      el.innerHTML = value && el.hasAttribute("data-inline") ? " · " + value : value;
    });
  } catch (e) {
    toast(errText(e), true);
  }
}

async function checkServices() {
  st.modal = { kind: "services", busy: true, viaVpn: !!st.status?.running, results: st.modal?.kind === "services" ? st.modal.results : [] };
  render();
  try {
    const results = await invoke<ServiceCheck[]>("check_services");
    if (st.modal?.kind === "services") { st.modal.results = results; st.modal.busy = false; }
  } catch (e) {
    if (st.modal?.kind === "services") st.modal.busy = false;
    toast(errText(e), true);
  }
  render();
}

/** Автообновление подписок раз в N часов и при запуске клиента (продвинутый режим → «Подписки»).
 *  Ошибки молчат - попробуем в следующий раз. */
let subsUpdating = false;
async function autoUpdateSubs(atStart = false) {
  const s = st.settings;
  const hours = s?.advanced.subs_refresh_hours ?? 0;
  if (!s || !hours || !s.subscriptions.length || subsUpdating) return;
  const now = Date.now() / 1000;
  if (!atStart && !s.subscriptions.some((sub) => !sub.updated || now - sub.updated >= hours * 3600)) return;
  subsUpdating = true;
  try { st.settings = await invoke<Settings>("refresh_subscriptions"); render(); } catch { /* попробуем позже */ }
  subsUpdating = false;
}

// ---------- напоминание о продлении ----------

async function checkReminder() {
  const s = st.settings;
  if (!s || !s.reminder.enabled || st.modal) return;
  const now = new Date();
  let mark: string;
  if (s.reminder.mode === "expire") {
    const exp = nearestExpire();
    if (!exp || Date.now() < (exp - 3 * 86400) * 1000) return;
    mark = `exp-${exp}`;
  } else {
    if (now.getDate() < (s.reminder.day || 20)) return;
    mark = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}`;
  }
  if (s.reminder.last_shown === mark) return;
  st.modal = { kind: "reminder" };
  await saveSettings((x) => { x.reminder.last_shown = mark; });
  const win = getCurrentWindow();
  try { await win.unminimize(); await win.show(); await win.setFocus(); } catch { /* окно и так на экране */ }
}

// ---------- обработчики ----------

const applied = () => t("Настройки применены");
const rulesApplied = () => t("Правила применены");

async function onAction(action: string, el: HTMLElement, ev: Event) {
  const s = st.settings!;
  const win = getCurrentWindow();
  switch (action) {
    case "nav": st.view = el.dataset.view as View; return render();
    case "win-min": return win.minimize();
    case "win-max": return win.toggleMaximize();
    case "win-close": return win.close();
    case "toggle-connect": tunRetries = 0; return toggleConnect(false, true);
    case "set-mode": {
      const mode = el.dataset.mode as Mode;
      if (mode === s.mode) return;
      return saveSettings((x) => { x.mode = mode; }, t("Режим переключён"));
    }
    case "select-server": {
      const id = el.dataset.id!;
      const auto = id === "auto";
      if (auto ? s.auto_server : !s.auto_server && id === s.selected) return;
      if (st.busy) return;
      try {
        st.status = await invoke<Status>("select_server", { id });
        st.settings = { ...st.settings!, selected: st.status.server, auto_server: st.status.auto };
        if (!auto) st.autoNow = null;
        if (st.status.running) { toast(auto ? t("Включён «Авто»: лучший сервер выбирает ядро") : t("Сервер переключён")); pingAll(); }
      } catch (e) { toast(errText(e), true); await refreshStatus(); }
      return render();
    }
    case "remove-server": {
      ev.stopPropagation();
      try { st.settings = await invoke<Settings>("remove_server", { id: el.dataset.id }); } catch (e) { toast(errText(e), true); }
      return render();
    }
    case "ping": return pingAll();
    case "check-services": return checkServices();
    case "open-add-server": st.modal = { kind: "add-server", busy: false, error: "" }; return render();
    case "refresh-subs": {
      try { st.settings = await invoke<Settings>("refresh_subscriptions"); toast(t("Подписка обновлена")); } catch (e) { toast(errText(e), true); }
      return render();
    }
    case "set-final": return saveSettings((x) => { x.rules.final_route = el.dataset.value as FinalRoute; }, rulesApplied());
    case "remove-app": {
      const list = el.dataset.list as AppList;
      return saveSettings((x) => { x.rules[list] = x.rules[list].filter((a) => a.exe !== el.dataset.exe); }, rulesApplied());
    }
    case "remove-domain": {
      const list = el.dataset.list as SiteList;
      return saveSettings((x) => { x.rules[list] = x.rules[list].filter((d) => d !== el.dataset.domain); }, rulesApplied());
    }
    case "site-tab": st.siteTab = el.dataset.list as SiteList; return render();
    case "show-list": st.modal = { kind: "list", list: el.dataset.list as AppList | SiteList, filter: "" }; render(); document.getElementById("list-filter")?.focus(); return;
    case "open-add-sites": st.modal = { kind: "add-sites", list: st.siteTab, text: "" }; render(); document.getElementById("site-list")?.focus(); return;
    case "set-site-list": if (st.modal?.kind === "add-sites") { st.modal.list = el.dataset.list as SiteList; render(); } return;
    case "confirm-add-sites": {
      const m = st.modal;
      if (m?.kind !== "add-sites") return;
      const { add, dup } = siteStats(m);
      if (!add.length) return toast(t("Нечего добавлять: всё уже есть в списке"), true);
      const other: SiteList = m.list === "proxy_domains" ? "direct_domains" : "proxy_domains";
      st.modal = null;
      st.siteTab = m.list;
      await saveSettings((x) => {
        // сайт не может быть одновременно в обоих списках
        x.rules[other] = x.rules[other].filter((d) => !add.includes(d));
        x.rules[m.list].push(...add);
      }, rulesApplied());
      if (dup) toast(t("Добавлено: {n}, дубликатов пропущено: {d}", { n: add.length, d: dup }));
      return;
    }
    case "toggle-preset": {
      const id = el.dataset.id!;
      return saveSettings((x) => {
        x.rules.presets = x.rules.presets.includes(id) ? x.rules.presets.filter((p) => p !== id) : [...x.rules.presets, id];
      }, rulesApplied());
    }
    case "open-add-app": {
      const list = el.dataset.list as AppList;
      st.modal = { kind: "add-app", list, tab: "running", text: "", loading: !st.status?.macos, procs: [], picked: new Set(), manual: [] };
      render();
      if (st.status?.macos) return;
      const procs = await invoke<Proc[]>("list_processes").catch(() => [] as Proc[]);
      if (st.modal?.kind === "add-app") { st.modal.procs = procs; st.modal.loading = false; render(); }
      return;
    }
    case "app-tab": if (st.modal?.kind === "add-app") { st.modal.tab = el.dataset.tab as "running" | "manual"; render(); document.getElementById("exe-list")?.focus(); } return;
    case "set-app-list": if (st.modal?.kind === "add-app") { st.modal.list = el.dataset.list as AppList; render(); } return;
    case "pick-exe": {
      const m = st.modal;
      if (m?.kind !== "add-app") return;
      try {
        const mac = st.status?.macos;
        const file = await open(mac ? { defaultPath: "/Applications" } : { filters: [{ name: t("Программы"), extensions: ["exe"] }] });
        if (typeof file !== "string") return;
        const exe = file.split(/[\\/]/).pop()!;
        const app = mac ? await invoke<Proc>("resolve_mac_app", { path: file }) : { exe, name: exe.replace(/\.exe$/i, "") };
        if (st.modal !== m) return;
        if (!m.manual.some((p) => p.exe === app.exe)) m.manual.push(app);
        if (!st.settings!.rules[m.list].some((p) => p.exe.toLowerCase() === app.exe.toLowerCase())) m.picked.add(app.exe);
        render();
      } catch (e) { toast(errText(e), true); }
      return;
    }
    case "confirm-add-app": {
      const m = st.modal;
      if (m?.kind !== "add-app") return;
      let add: Proc[];
      let skipped = 0;
      if (m.tab === "manual") {
        const stats = manualStats(m);
        add = stats.add.map((exe) => ({ name: st.status?.macos ? exe : exe.replace(/\.exe$/i, ""), exe }));
        skipped = stats.dup;
      } else {
        const pool = [...m.manual, ...m.procs];
        add = [...m.picked].map((exe) => pool.find((p) => p.exe === exe)!).filter(Boolean);
      }
      if (!add.length) return toast(t("Нечего добавлять: всё уже есть в списке"), true);
      const other: AppList = m.list === "proxy_apps" ? "direct_apps" : "proxy_apps";
      st.modal = null;
      await saveSettings((x) => {
        for (const p of add) {
          // приложение не может быть одновременно в обоих списках
          x.rules[other] = x.rules[other].filter((a) => a.exe.toLowerCase() !== p.exe.toLowerCase());
          if (!x.rules[m.list].some((a) => a.exe.toLowerCase() === p.exe.toLowerCase())) x.rules[m.list].push({ name: p.name, exe: p.exe });
        }
      }, rulesApplied());
      if (skipped) toast(t("Добавлено: {n}, дубликатов пропущено: {d}", { n: add.length, d: skipped }));
      return;
    }
    case "toggle-advanced": return saveSettings((x) => { x.advanced.enabled = !x.advanced.enabled; });
    case "adv-tab": st.advTab = el.dataset.tab as AdvTab; return render();
    case "adv-toggle": {
      const field = el.dataset.field as keyof Advanced;
      return saveSettings((x) => { (x.advanced as unknown as Record<string, boolean>)[field] = !x.advanced[field]; }, applied());
    }
    case "toggle-lan": return saveSettings((x) => { x.advanced.allow_lan = !x.advanced.allow_lan; }, applied());
    case "reset-advanced": return saveSettings((x) => { x.advanced = structuredClone(st.defaults!); }, t("Настройки сброшены"));
    case "show-config": {
      try {
        const text = await invoke<string>("preview_config");
        st.modal = { kind: "text", title: t("Итоговый конфиг sing-box"), text };
      } catch (e) { toast(errText(e), true); }
      return render();
    }
    case "show-logs": {
      const modal: Modal = { kind: "text", title: t("Логи ядра"), text: "" };
      st.modal = modal;
      render();
      const refreshLogs = async () => {
        if (st.modal !== modal) return;
        try {
          const text = (await invoke<string[]>("get_logs")).join("\n");
          if (st.modal !== modal) return;
          if (modal.text !== text) {
            modal.text = text;
            const pre = document.getElementById("text-pre");
            if (pre) {
              const atEnd = pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 4;
              pre.textContent = text || t("Пусто");
              if (atEnd) pre.scrollTop = pre.scrollHeight;
            }
          }
          setTimeout(refreshLogs, 500);
        } catch (e) { if (st.modal === modal) toast(errText(e), true); }
      };
      return refreshLogs();
    }
    case "open-data-dir": return invoke("open_data_dir").catch((e: unknown) => toast(errText(e), true));
    case "install-tun": return installTunService();
    case "tun-once":
      if (st.modal?.kind !== "tun-service" || st.installingTun) return;
      localStorage.setItem("tun-service-connect-dismissed", "1");
      st.modal = null;
      return toggleConnect();
    case "toggle-autostart": {
      st.autostartBusy = true;
      render();
      try {
        st.autostart = await invoke<boolean>("set_autostart", { enabled: !st.autostart });
        toast(st.autostart ? t("Автозапуск включён") : t("Автозапуск выключен"));
      } catch (e) { toast(errText(e), true); }
      st.autostartBusy = false;
      return render();
    }
    case "toggle-autoconnect":
      if (!s.general.autoconnect && s.mode === "tun" && st.status?.windows && !st.tunService) {
        return offerTunService("autoconnect");
      }
      return saveSettings((x) => { x.general.autoconnect = !x.general.autoconnect; });
    case "toggle-tray": return saveSettings((x) => { x.general.close_to_tray = !x.general.close_to_tray; });
    case "set-theme": return saveSettings((x) => { x.general.theme = el.dataset.value as Theme; });
    case "set-language": {
      return saveSettings(x => { x.general.language = el.dataset.value as LangSetting; });
    }
    case "export-settings": {
      const path = await save({ defaultPath: "shredingerbox-settings.json", filters: [{ name: "JSON", extensions: ["json"] }] });
      if (!path) return;
      try { await invoke("export_settings", { path }); toast(t("Настройки сохранены. В файле есть твои ключи - не выкладывай его")); } catch (e) { toast(errText(e), true); }
      return;
    }
    case "import-settings": {
      const path = await open({ multiple: false, filters: [{ name: "JSON", extensions: ["json"] }] });
      if (typeof path !== "string") return;
      try {
        st.settings = await invoke<Settings>("import_settings", { path });
        applyLanguage();
        await refreshStatus();
        toast(t("Настройки загружены"));
        pingAll();
      } catch (e) { toast(errText(e), true); }
      return render();
    }
    case "remove-sub": {
      try { st.settings = await invoke<Settings>("remove_subscription", { url: el.dataset.url }); toast(t("Подписка удалена")); } catch (e) { toast(errText(e), true); }
      return render();
    }
    case "toggle-updates": return saveSettings((x) => { x.general.check_updates = !x.general.check_updates; });
    case "check-update-now": return checkUpdate(true);
    case "snooze-update":
      if (st.modal?.kind === "update") updateSnoozed = st.modal.version;
      st.modal = null;
      return render();
    case "install-update": {
      const m = st.modal;
      if (m?.kind !== "update") return;
      m.busy = true; m.error = ""; render();
      try {
        await invoke("install_update"); // при успехе клиент перезапустится сам
        if (st.status?.portable) { st.modal = null; render(); toast(t("Скачай zip и распакуй поверх папки с программой")); }
      } catch (e) {
        if (st.modal?.kind === "update") { st.modal.busy = false; st.modal.error = errText(e); }
        render();
      }
      return;
    }
    case "toggle-clipboard": return saveSettings((x) => { x.general.clipboard_offer = !x.general.clipboard_offer; });
    case "dismiss-clipboard":
      if (st.modal?.kind === "clipboard") clipboardDismissed = st.modal.text;
      st.modal = null;
      return render();
    case "accept-clipboard": {
      const m = st.modal;
      if (m?.kind !== "clipboard") return;
      m.busy = true; m.error = ""; render();
      try {
        st.settings = await invoke<Settings>("add_from_text", { text: m.text });
        clipboardDismissed = m.text;
        st.modal = null;
        toast(t("Добавлено - можно подключаться"));
        pingAll();
      } catch (e) {
        if (st.modal?.kind === "clipboard") { st.modal.busy = false; st.modal.error = errText(e); }
      }
      return render();
    }
    case "toggle-reminder": return saveSettings((x) => { x.reminder.enabled = !x.reminder.enabled; });
    case "set-reminder-mode": return saveSettings((x) => { x.reminder.mode = el.dataset.value as "day" | "expire"; x.reminder.last_shown = null; });
    case "reminder-disable":
      st.modal = null;
      await saveSettings((x) => { x.reminder.enabled = false; });
      return toast(t("Напоминание выключено - включить можно в настройках"));
    case "close-modal": st.modal = null; return render();
    case "overlay": if (ev.target === el) { st.modal = null; render(); } return;
  }
}

document.addEventListener("click", (ev) => {
  const el = (ev.target as HTMLElement).closest<HTMLElement>("[data-action]");
  if (!el || !st.settings) return;
  // Нажатие на крестик внутри строки сервера не должно выбирать сервер.
  if (el.dataset.action === "select-server" && (ev.target as HTMLElement).closest("[data-action='remove-server']")) return;
  onAction(el.dataset.action!, el, ev);
});

document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape" && st.modal) { st.modal = null; render(); }
  const el = ev.target as HTMLElement;
  if ((ev.key === "Enter" || ev.key === " ") && el.dataset?.action === "select-server") { ev.preventDefault(); onAction("select-server", el, ev); }
});

/** Обновить счётчик и кнопку «Добавить» в окне добавления, не перерисовывая поле ввода. */
function updateAddButton(statsId: string, btnId: string, stats: { add: string[]; dup: number }) {
  const info = document.getElementById(statsId);
  const btn = document.getElementById(btnId) as HTMLButtonElement | null;
  if (info) info.textContent = statsText(stats);
  if (btn) {
    btn.disabled = stats.add.length === 0;
    btn.textContent = addLabel(stats.add.length);
  }
}

document.addEventListener("input", (ev) => {
  const el = ev.target as HTMLTextAreaElement;
  if (el.dataset.input === "list-filter" && st.modal?.kind === "list") {
    // Перерисовываем только список, чтобы не сбить курсор в поле поиска.
    st.modal.filter = el.value;
    const box = document.getElementById("full-list");
    if (box) box.innerHTML = ruleRows(st.modal.list, st.modal.filter);
    return;
  }
  if (el.dataset.input === "site-list" && st.modal?.kind === "add-sites") {
    st.modal.text = el.value;
    return updateAddButton("site-stats", "add-sites-btn", siteStats(st.modal));
  }
  if (el.dataset.input !== "exe-list" || st.modal?.kind !== "add-app") return;
  st.modal.text = el.value;
  updateAddButton("exe-stats", "add-app-btn", manualStats(st.modal));
});

document.addEventListener("change", async (ev) => {
  const el = ev.target as HTMLInputElement;
  const kind = el.dataset.change;
  if (!kind) return;
  const field = el.dataset.field as keyof Advanced;
  const setAdv = (value: unknown) => saveSettings((x) => { (x.advanced as unknown as Record<string, unknown>)[field] = value; }, applied());
  switch (kind) {
    case "pick": {
      if (st.modal?.kind !== "add-app") return;
      const exe = el.dataset.exe!;
      el.checked ? st.modal.picked.add(exe) : st.modal.picked.delete(exe);
      return render();
    }
    case "port": {
      const port = Number(el.value);
      if (port >= 1024 && port <= 65535) saveSettings((x) => { x.advanced.mixed_port = port; }, applied());
      else toast(t("Порт должен быть от 1024 до 65535"), true);
      return;
    }
    case "log": return saveSettings((x) => { x.advanced.log_level = el.value; }, applied());
    case "adv-dns-type": return saveSettings((x) => { x.advanced.remote_dns_type = el.value; }, applied());
    case "adv-text": return setAdv(el.value.trim());
    case "adv-select": return setAdv(el.value);
    case "adv-number": {
      const n = Number(el.value);
      if (!Number.isFinite(n) || n < 0) return toast(t("Нужно число"), true);
      return setAdv(Math.round(n));
    }
    case "adv-list": return setAdv(el.value.split(/[\s,;]+/).map((x) => x.trim()).filter(Boolean));
    case "reminder-day": return saveSettings((x) => { x.reminder.day = Number(el.value) || 20; x.reminder.last_shown = null; });
    case "reminder-note": return saveSettings((x) => { x.reminder.note = el.value.trim(); });
    case "sub-name": {
      try { st.settings = await invoke<Settings>("rename_subscription", { url: el.dataset.url, name: el.value }); } catch (e) { toast(errText(e), true); }
      return render();
    }
  }
});

document.addEventListener("submit", async (ev) => {
  const form = ev.target as HTMLFormElement;
  ev.preventDefault();
  if (form.dataset.form === "add-server" && st.modal?.kind === "add-server") {
    const text = (form.elements.namedItem("link") as HTMLTextAreaElement).value;
    st.modal.busy = true; st.modal.error = "";
    render();
    try {
      st.settings = await invoke<Settings>("add_from_text", { text });
      st.modal = null;
      toast(t("Сервер добавлен"));
      pingAll();
    } catch (e) {
      if (st.modal?.kind === "add-server") { st.modal.busy = false; st.modal.error = errText(e); }
    }
    render();
  }
});

// ---------- запуск ----------

async function init() {
  render();
  const full: { settings: Settings; status: Status; presets: Preset[]; defaults: Advanced } = await invoke("get_state");
  st.settings = full.settings;
  st.status = full.status;
  st.presets = full.presets;
  st.defaults = full.defaults;
  applyLanguage();
  render();

  await listen<Status>("connection-changed", ({ payload }) => {
    st.status = payload;
    if (payload.running) {
      startTraffic();
      void refreshAuto().then(() => { if (!st.modal && st.view === "main") render(); });
    } else {
      stopTraffic();
      st.autoNow = null;
    }
    render();
  });
  await listen("tray-toggle", () => { tunRetries = 0; toggleConnect(false, true); });
  await listen<{ code: number | null; last: string }>("core-exit", (e: { payload: { code: number | null; last: string } }) => {
    stopTraffic();
    if (st.status) st.status.running = false;
    syncIndicators();
    const last = e.payload.last || "";
    // Частая ошибка Windows при быстром перезапуске TUN - просто пробуем ещё раз.
    if (/configure tun interface/i.test(last) && tunRetries < 2 && Date.now() - st.connectedAt < 60000) {
      tunRetries++;
      st.busy = true;
      render();
      setTimeout(async () => {
        await refreshStatus();
        st.busy = false;
        if (!st.status?.running && st.settings?.servers.length) await toggleConnect();
        else render();
      }, 2000);
      return;
    }
    toast(t("Ядро остановилось") + (last ? ": " + last : ""), true);
  });

  setInterval(() => {
    const el = document.getElementById("timer");
    if (el && st.status?.running) el.textContent = `· ${elapsed()}`;
  }, 1000);
  await refreshUsage();
  render();
  setInterval(() => { if (st.status?.running) refreshUsage(); }, 5000);

  checkReminder();
  setInterval(checkReminder, 30 * 60 * 1000);
  autoUpdateSubs(true);
  setInterval(() => autoUpdateSubs(), 15 * 60 * 1000);
  if (full.settings.servers.length) pingAll();
  if (full.status.windows) {
    const refreshService = async () => {
      const available = await invoke<boolean>("tun_service_available").catch(() => false);
      if (available === st.tunService) return;
      st.tunService = available;
      if (st.view === "settings" && !st.modal) render();
    };
    await refreshService();
    window.addEventListener("focus", () => { if (!st.installingTun) void refreshService(); });
  }
  st.autostart = await invoke<boolean>("get_autostart").catch(() => false);
  syncIndicators();
  render();
  await showWhatsNew();
  const flags: { autostart: boolean; autoconnect: boolean } = await invoke("startup_flags");
  // Буфер проверяем при запуске и каждый раз, когда окно получает фокус.
  if (!flags.autostart) checkClipboard();
  window.addEventListener("focus", () => checkClipboard());
  await listen<number>("update-progress", (e: { payload: number }) => {
    if (st.modal?.kind === "update") {
      st.modal.progress = e.payload;
      const bar = document.getElementById("upd-bar");
      if (bar) bar.style.width = `${e.payload}%`;
    }
  });
  // Обновления: через 10 секунд после запуска и дальше раз в 6 часов.
  setTimeout(() => checkUpdate(), 10_000);
  setInterval(() => checkUpdate(), 6 * 60 * 60 * 1000);
  const shouldConnect = flags.autoconnect || (flags.autostart && full.settings.general.autoconnect);
  if (shouldConnect && !st.status?.running) await toggleConnect(flags.autostart);
}

init().catch((e) => {
  root.innerHTML = `<div style="padding:32px">${t("Не удалось запустить интерфейс")}: ${esc(errText(e))}</div>`;
});
