import { invoke } from "@tauri-apps/api/core";
import { st } from "./state";
import { speed, usageOf, usageLong } from "./views";

let ws: WebSocket | null = null;
let retryTraffic = 0;
export async function refreshUsage() {
  try { st.usage = await invoke<typeof st.usage>("get_traffic"); } catch { return; }
  document.querySelectorAll<HTMLElement>("[data-usage-id]").forEach((el) => {
    const u = usageOf(el.dataset.usageId!);
    el.textContent = u.short;
    el.title = u.title;
  });
  document.querySelectorAll<HTMLElement>("[data-usage-long]").forEach((el) => {
    const u = usageOf(el.dataset.usageLong!);
    el.textContent = usageLong(u.short);
    el.title = u.title;
  });
}

export function startTraffic(attempt = 0) {
  stopTraffic();
  const s = st.status;
  if (!s?.running) return;
  ws = new WebSocket(`ws://127.0.0.1:${s.api_port}/traffic?token=${encodeURIComponent(s.secret)}`);
  ws.onmessage = (ev) => {
    try {
      const d = JSON.parse(ev.data);
      st.traffic = { up: d.up ?? 0, down: d.down ?? 0 };
      const down = document.getElementById("spd-down");
      const up = document.getElementById("spd-up");
      if (down) down.textContent = speed(st.traffic.down);
      if (up) up.textContent = speed(st.traffic.up);
    } catch { /* пропускаем битые сообщения */ }
  };
  ws.onclose = () => {
    // Ядро могло ещё не поднять API - пробуем пару раз.
    if (attempt < 5 && st.status?.running) retryTraffic = window.setTimeout(() => startTraffic(attempt + 1), 700);
  };
}

export function stopTraffic() {
  window.clearTimeout(retryTraffic);
  if (ws) { ws.onclose = null; ws.onmessage = null; ws.close(); ws = null; }
  st.traffic = { up: 0, down: 0 };
}

/** Узнать у ядра, какой сервер выбрало «Авто». */
export async function refreshAuto() {
  if (!st.settings?.auto_server || !st.status?.running) { st.autoNow = null; return; }
  st.autoNow = await invoke<string | null>("auto_current").catch(() => null);
}
