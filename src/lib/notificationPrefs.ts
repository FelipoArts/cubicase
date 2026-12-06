// ============================================================
// Notificações do Windows
// ============================================================
// Avisam o que importa (servidor no ar, crash, instalação pronta, "Preparar e jogar" terminou...) para quem deixou o
// Cubicase minimizado ou na bandeja. Regras que valem para todas:
//  - só aparecem quando a janela NÃO está à frente (com o app na sua frente, o banner de dentro já basta);
//  - cada categoria liga/desliga em Configurações > Notificações, e existe um interruptor geral;
//  - o mesmo aviso não se repete em sequência (cooldown por chave);
//  - o texto nunca leva códigos de servidor nem endereços, porque a notificação aparece até na tela bloqueada.
// Clicar na notificação não faz nada de especial (o Windows só a dispensa).
// ============================================================

export type NotificationCategory =
  | "serverState"
  | "serverCrashed"
  | "installDone"
  | "idleShutdown"
  | "remoteStart"
  | "backup"
  | "connection"
  | "guestPrepared"
  | "followedOnline"
  | "playerJoined"
  | "performance"
  | "diskLow"
  | "updateAvailable";

export type NotificationGroup = "host" | "guest" | "extra";

export const NOTIFICATION_CATEGORIES: { id: NotificationCategory; group: NotificationGroup; defaultOn: boolean }[] = [
  { id: "serverState", group: "host", defaultOn: true },
  { id: "serverCrashed", group: "host", defaultOn: true },
  { id: "installDone", group: "host", defaultOn: true },
  { id: "idleShutdown", group: "host", defaultOn: true },
  { id: "remoteStart", group: "host", defaultOn: true },
  { id: "backup", group: "host", defaultOn: true },
  { id: "connection", group: "host", defaultOn: true },
  { id: "guestPrepared", group: "guest", defaultOn: true },
  { id: "followedOnline", group: "guest", defaultOn: true },
  // Avisos que podem virar barulho: começam desligados.
  { id: "playerJoined", group: "extra", defaultOn: false },
  { id: "performance", group: "extra", defaultOn: false },
  { id: "diskLow", group: "extra", defaultOn: false },
  { id: "updateAvailable", group: "extra", defaultOn: false },
];

export interface NotificationPrefs {
  /** Interruptor geral. */
  enabled: boolean;
  categories: Record<NotificationCategory, boolean>;
}

export function defaultNotificationPrefs(): NotificationPrefs {
  const categories = {} as Record<NotificationCategory, boolean>;
  for (const c of NOTIFICATION_CATEGORIES) categories[c.id] = c.defaultOn;
  return { enabled: true, categories };
}

/** Lê o que estava salvo e completa com o padrão (uma categoria nova nunca fica "indefinida"). */
export function normalizeNotificationPrefs(raw: unknown): NotificationPrefs {
  const base = defaultNotificationPrefs();
  if (!raw || typeof raw !== "object") return base;
  const r = raw as { enabled?: unknown; categories?: Record<string, unknown> };
  if (typeof r.enabled === "boolean") base.enabled = r.enabled;
  if (r.categories && typeof r.categories === "object") {
    for (const c of NOTIFICATION_CATEGORIES) {
      const v = r.categories[c.id];
      if (typeof v === "boolean") base.categories[c.id] = v;
    }
  }
  return base;
}

export const DEFAULT_COOLDOWN_MS = 30_000;

export interface SendDecisionInput {
  prefs: NotificationPrefs;
  category: NotificationCategory;
  /** A janela do Cubicase está à frente? */
  windowFocused: boolean;
  now: number;
  /** Quando este mesmo aviso (mesma chave) saiu pela última vez. */
  lastSentAt: number | undefined;
  cooldownMs: number;
  /** Avisos que fazem sentido mesmo com a janela à frente (nenhum hoje; fica para o teste do botão em Configurações). */
  ignoreFocus?: boolean;
}

/** A regra inteira, sem efeitos: serve para testar sem Windows. */
export function shouldSendNotification(input: SendDecisionInput): boolean {
  const { prefs, category, windowFocused, now, lastSentAt, cooldownMs, ignoreFocus } = input;
  if (!prefs.enabled || !prefs.categories[category]) return false;
  if (windowFocused && !ignoreFocus) return false;
  if (lastSentAt !== undefined && now - lastSentAt < cooldownMs) return false;
  return true;
}
