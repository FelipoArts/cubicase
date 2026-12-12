import { invoke } from "@tauri-apps/api/core";
import { t, type TKey, type TVars } from "@/i18n";
import { useAppStore } from "@/app/store";
import { DEFAULT_COOLDOWN_MS, shouldSendNotification, type NotificationCategory, type NotificationPrefs } from "@/lib/notificationPrefs";

// Envio das notificações (as regras e as categorias estão em notificationPrefs.ts, sem depender da store).

export { DEFAULT_COOLDOWN_MS, NOTIFICATION_CATEGORIES, defaultNotificationPrefs, normalizeNotificationPrefs, shouldSendNotification } from "@/lib/notificationPrefs";
export type { NotificationCategory, NotificationGroup, NotificationPrefs } from "@/lib/notificationPrefs";

const lastSent = new Map<string, number>();

/** Só existe dentro do app (no navegador de desenvolvimento não há janela do Windows): fora dele, "em foco" = não avisa. */
async function windowIsFocused(): Promise<boolean> {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return true;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const win = getCurrentWindow();
    const [focused, visible, minimized] = await Promise.all([win.isFocused(), win.isVisible(), win.isMinimized()]);
    return focused && visible && !minimized;
  } catch {
    return typeof document !== "undefined" ? document.hasFocus() : true;
  }
}

async function send(title: string, body: string): Promise<boolean> {
  try {
    const { isPermissionGranted, requestPermission, sendNotification } = await import("@tauri-apps/plugin-notification");
    let granted = await isPermissionGranted();
    if (!granted) granted = (await requestPermission()) === "granted";
    if (!granted) return false;
    sendNotification({ title, body });
    return true;
  } catch {
    return false; // sem plugin (navegador de desenvolvimento) ou o Windows recusou: o banner de dentro já cobre
  }
}

export interface NotifyContent {
  title: TKey;
  body: TKey;
  vars?: TVars;
}

export interface NotifyOptions {
  /** Distingue avisos da mesma categoria (ex.: um por servidor). Padrão: só a categoria. */
  key?: string;
  cooldownMs?: number;
  ignoreFocus?: boolean;
}

/**
 * Pede uma notificação. Devolve true se saiu. Nunca lança: avisar é um extra e não pode atrapalhar o que o app estava
 * fazendo.
 */
export async function notify(category: NotificationCategory, content: NotifyContent, options: NotifyOptions = {}): Promise<boolean> {
  try {
    const prefs = useAppStore.getState().notificationPrefs;
    const dedupeKey = `${category}:${options.key ?? ""}`;
    const now = Date.now();
    const cooldownMs = options.cooldownMs ?? DEFAULT_COOLDOWN_MS;
    // Confere o que é barato antes de perguntar ao Windows pelo foco.
    const quick = shouldSendNotification({ prefs, category, windowFocused: false, now, lastSentAt: lastSent.get(dedupeKey), cooldownMs, ignoreFocus: true });
    if (!quick) return false;
    if (!options.ignoreFocus && (await windowIsFocused())) return false;
    lastSent.set(dedupeKey, now);
    return await send(t(content.title, content.vars), t(content.body, content.vars));
  } catch {
    return false;
  }
}

/**
 * Copia as preferências de notificação para o Rust, que avisa sozinho (servidor no ar/desligou/caiu, backup, jogador
 * entrou, pouco disco) mesmo com a janela escondida: src-tauri/src/notifier.rs.
 */
export function pushNotificationPrefs(prefs: NotificationPrefs): Promise<void> {
  return invoke<void>("set_notification_prefs", { enabled: prefs.enabled, categories: prefs.categories }).catch(() => {});
}

/** Nome para o texto do aviso: o do servidor, ou "Seu servidor" quando não se sabe qual é. */
export function serverLabel(name: string | null | undefined): string {
  return name && name.trim() ? name : t("nt.server.fallback");
}

/** O botão "Enviar uma notificação de teste" de Configurações: ignora interruptores e foco, para confirmar que o Windows mostra. */
export async function sendTestNotification(): Promise<boolean> {
  return send(t("settings.notifications.testTitle"), t("settings.notifications.testBody"));
}

/** Só para os testes. */
export function resetNotificationMemory(): void {
  lastSent.clear();
}
