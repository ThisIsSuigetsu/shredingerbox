import { type Release } from "./changelog";
import { type LangSetting } from "./i18n";

// ---------- типы (зеркало Rust-структур) ----------

export type Mode = "tun" | "proxy";
export type Theme = "system" | "dark" | "light";
export type FinalRoute = "proxy" | "direct";
export interface Server { id: string; name: string; link: string; subscription: string | null }
interface AppRule { name: string; exe: string }
export interface SubInfo { upload: number; download: number; total: number; expire: number | null }
export interface Subscription { url: string; name: string; updated: number | null; info: SubInfo | null }
export interface Advanced {
  enabled: boolean; mixed_port: number; allow_lan: boolean; log_level: string;
  remote_dns: string; remote_dns_type: string; direct_dns: string; dns_strategy: string;
  tun_stack: string; tun_mtu: number; tun_strict_route: boolean; tun_ipv6: boolean;
  sniff: boolean; bypass_lan: boolean; block_quic: boolean; proxy_ips: string[]; direct_ips: string[];
  subs_refresh_hours: number; sub_user_agent: string;
}
export interface Settings {
  mode: Mode;
  servers: Server[];
  subscriptions: Subscription[];
  selected: string | null;
  auto_server: boolean;
  rules: { final_route: FinalRoute; proxy_apps: AppRule[]; direct_apps: AppRule[]; proxy_domains: string[]; direct_domains: string[]; presets: string[] };
  advanced: Advanced;
  reminder: { enabled: boolean; last_shown: string | null; day: number; note: string; mode: "day" | "expire" };
  general: { autoconnect: boolean; close_to_tray: boolean; clipboard_offer: boolean; check_updates: boolean; theme: Theme; language: LangSetting };
  seen_version: string | null;
}
export interface Status { running: boolean; mode: Mode; server: string | null; api_port: number; secret: string; elevated: boolean; windows: boolean; macos: boolean; tun: boolean; portable: boolean; auto: boolean; autostart: boolean }
export interface Preset { id: string; title: string; domains: string[] }
export interface Ping { id: string; ms: number | null; udp: boolean; via_vpn: boolean }
export interface Proc { name: string; exe: string }
export interface ServiceCheck { name: string; ok: boolean; ms: number | null; detail: string }
export type View = "main" | "servers" | "rules" | "settings";
export type AdvTab = "main" | "dns" | "tun" | "routing" | "subs";
export type AppList = "proxy_apps" | "direct_apps";
export type SiteList = "proxy_domains" | "direct_domains";
interface Usage { up: number; down: number }
export type Modal =
  | { kind: "tun-service"; intent: "connect" | "autoconnect"; waiting: boolean }
  | { kind: "add-server"; busy: boolean; error: string }
  | { kind: "add-app"; list: AppList; tab: "running" | "manual"; text: string; loading: boolean; procs: Proc[]; picked: Set<string>; manual: Proc[] }
  | { kind: "add-sites"; list: SiteList; text: string }
  | { kind: "list"; list: AppList | SiteList; filter: string }
  | { kind: "reminder" }
  | { kind: "clipboard"; text: string; busy: boolean; error: string }
  | { kind: "update"; version: string; current: string; notes: string; busy: boolean; progress: number; error: string }
  | { kind: "whatsnew"; releases: Release[] }
  | { kind: "services"; busy: boolean; viaVpn: boolean; results: ServiceCheck[] }
  | { kind: "text"; title: string; text: string };

// ---------- состояние ----------

export const st = {
  view: "main" as View,
  advTab: "main" as AdvTab,
  settings: null as Settings | null,
  status: null as Status | null,
  presets: [] as Preset[],
  defaults: null as Advanced | null,
  busy: false,
  pings: {} as Record<string, Ping>,
  connectedAt: 0,
  traffic: { up: 0, down: 0 },
  modal: null as Modal | null,
  toast: null as { text: string; error: boolean } | null,
  autostart: false,
  autostartBusy: false,
  tunService: false,
  installingTun: false,
  siteTab: "proxy_domains" as SiteList,
  /** Какой сервер сейчас выбрало «Авто» (id), пока VPN включён. */
  autoNow: null as string | null,
  /** Расход трафика по серверам за текущий месяц. */
  usage: { month: "", servers: {} as Record<string, Usage> },
};

export const root = document.getElementById("app")!;
/** Версия из package.json - Vite подставляет её при сборке. */
declare const __APP_VERSION__: string;
export const APP_VERSION = typeof __APP_VERSION__ === "string" ? __APP_VERSION__ : "dev";
