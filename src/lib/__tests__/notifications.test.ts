import { describe, it, expect } from "vitest";
import {
  NOTIFICATION_CATEGORIES,
  defaultNotificationPrefs,
  normalizeNotificationPrefs,
  shouldSendNotification,
  DEFAULT_COOLDOWN_MS,
} from "@/lib/notificationPrefs";

const base = {
  prefs: defaultNotificationPrefs(),
  category: "serverState" as const,
  windowFocused: false,
  now: 1_000_000,
  lastSentAt: undefined as number | undefined,
  cooldownMs: DEFAULT_COOLDOWN_MS,
};

describe("padrões das notificações", () => {
  it("os avisos essenciais começam ligados e os que podem virar barulho, desligados", () => {
    const p = defaultNotificationPrefs();
    expect(p.enabled).toBe(true);
    for (const id of ["serverState", "serverCrashed", "installDone", "guestPrepared", "followedOnline", "backup", "connection"] as const) {
      expect(p.categories[id], id).toBe(true);
    }
    for (const id of ["playerJoined", "performance", "diskLow", "updateAvailable"] as const) {
      expect(p.categories[id], id).toBe(false);
    }
  });

  it("toda categoria tem padrão e grupo", () => {
    const p = defaultNotificationPrefs();
    expect(Object.keys(p.categories).sort()).toEqual(NOTIFICATION_CATEGORIES.map((c) => c.id).sort());
    expect(new Set(NOTIFICATION_CATEGORIES.map((c) => c.group))).toEqual(new Set(["host", "guest", "extra"]));
  });
});

describe("preferências salvas", () => {
  it("completa o que faltava (categoria nova) com o padrão e respeita o que o usuário escolheu", () => {
    const out = normalizeNotificationPrefs({ enabled: false, categories: { serverState: false, playerJoined: true } });
    expect(out.enabled).toBe(false);
    expect(out.categories.serverState).toBe(false);
    expect(out.categories.playerJoined).toBe(true);
    expect(out.categories.serverCrashed).toBe(true); // não estava salvo: padrão
  });

  it("lixo vira o padrão", () => {
    expect(normalizeNotificationPrefs(null)).toEqual(defaultNotificationPrefs());
    expect(normalizeNotificationPrefs("x")).toEqual(defaultNotificationPrefs());
    expect(normalizeNotificationPrefs({ enabled: "sim", categories: { serverState: "não" } })).toEqual(defaultNotificationPrefs());
  });
});

describe("quando uma notificação sai", () => {
  it("sai quando está ligada, a janela não está à frente e não repetiu", () => {
    expect(shouldSendNotification(base)).toBe(true);
  });

  it("não sai com a janela à frente (o banner de dentro já cobre), a não ser que se peça", () => {
    expect(shouldSendNotification({ ...base, windowFocused: true })).toBe(false);
    expect(shouldSendNotification({ ...base, windowFocused: true, ignoreFocus: true })).toBe(true);
  });

  it("respeita o interruptor geral e o da categoria", () => {
    expect(shouldSendNotification({ ...base, prefs: { ...base.prefs, enabled: false } })).toBe(false);
    expect(shouldSendNotification({ ...base, prefs: { ...base.prefs, categories: { ...base.prefs.categories, serverState: false } } })).toBe(false);
    // categoria desligada por padrão
    expect(shouldSendNotification({ ...base, category: "playerJoined" })).toBe(false);
  });

  it("não repete o mesmo aviso dentro do tempo de espera, e libera depois", () => {
    expect(shouldSendNotification({ ...base, lastSentAt: base.now - 5_000 })).toBe(false);
    expect(shouldSendNotification({ ...base, lastSentAt: base.now - DEFAULT_COOLDOWN_MS - 1 })).toBe(true);
    expect(shouldSendNotification({ ...base, lastSentAt: base.now - 5_000, cooldownMs: 1_000 })).toBe(true);
  });
});

import { ptBR, en } from "@/i18n/messages";
import { sanitizePersisted, useAppStore } from "@/app/store";
import { joinedSummary, LOW_DISK_BYTES } from "@/app/useNotificationWatchers";

describe("textos das notificações", () => {
  it("cada categoria tem título e explicação nos dois idiomas (a tela de Configurações usa esses nomes)", () => {
    for (const c of NOTIFICATION_CATEGORIES) {
      for (const dict of [ptBR, en] as Record<string, string>[]) {
        expect(dict[`settings.notifications.cat.${c.id}.title`], c.id).toBeTruthy();
        expect(dict[`settings.notifications.cat.${c.id}.hint`], c.id).toBeTruthy();
      }
    }
  });

  it("nenhum texto de aviso carrega código de servidor nem endereço (a notificação aparece até na tela bloqueada)", () => {
    const placeholders = (dict: Record<string, string>) =>
      Object.entries(dict).filter(([k]) => k.startsWith("nt.")).flatMap(([, v]) => [...v.matchAll(/\{(\w+)\}/g)].map((m) => m[1]));
    for (const dict of [ptBR, en] as Record<string, string>[]) {
      const used = new Set(placeholders(dict));
      for (const forbidden of ["code", "shortCode", "address", "ip", "host", "link"]) expect(used.has(forbidden), forbidden).toBe(false);
    }
  });
});

describe("preferências na store", () => {
  it("o que estava salvo de uma versão antiga é completado com o padrão, e lixo é descartado", () => {
    const out = sanitizePersisted({ notificationPrefs: { enabled: false, categories: { serverState: false } } });
    expect(out.notificationPrefs?.enabled).toBe(false);
    expect(out.notificationPrefs?.categories.serverState).toBe(false);
    expect(out.notificationPrefs?.categories.serverCrashed).toBe(true);
    expect(sanitizePersisted({ notificationPrefs: 42 }).notificationPrefs).toEqual(defaultNotificationPrefs());
  });

  it("a ação normaliza o que recebe", () => {
    useAppStore.getState().setNotificationPrefs({ enabled: true, categories: { playerJoined: true } } as never);
    expect(useAppStore.getState().notificationPrefs.categories.playerJoined).toBe(true);
    expect(useAppStore.getState().notificationPrefs.categories.serverState).toBe(true);
  });
});

describe("ajudantes dos observadores", () => {
  it("um jogador, ou vários que entraram em seguida", () => {
    expect(joinedSummary(["Ana"])).toEqual({ many: false, first: "Ana", count: 1 });
    expect(joinedSummary(["Ana", "Beto", "Cris"])).toEqual({ many: true, first: "Ana", count: 3 });
  });

  it("o limite de disco é de 5 GB", () => {
    expect(LOW_DISK_BYTES).toBe(5 * 1024 ** 3);
  });
});
