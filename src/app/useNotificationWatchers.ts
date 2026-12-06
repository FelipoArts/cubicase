"use client";

import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "@/app/store";
import { notify, serverLabel } from "@/lib/notifications";
import { formatBytes } from "@/lib/modSync";

// ============================================================
// Avisos que nascem de observar o estado (e não de um evento pontual)
// ============================================================
// - Quem entrou no servidor: compara a lista de jogadores e junta quem entra em seguida num aviso só.
// - Pouco espaço no disco: enquanto o servidor está ligado, confere de tempos em tempos onde ele grava.
// Os dois começam desligados em Configurações > Notificações (ver NOTIFICATION_CATEGORIES).
// ============================================================

/** Quem entra com poucos segundos de diferença vira um aviso só ("3 jogadores entraram"). */
const JOIN_GROUP_MS = 4000;
const DISK_CHECK_MS = 10 * 60_000;
/** Abaixo disto o aviso sai (um mundo e os backups crescem rápido). */
export const LOW_DISK_BYTES = 5 * 1024 * 1024 * 1024;

/** Texto do aviso de jogadores, sem depender do React (testável). */
export function joinedSummary(joined: string[]): { many: boolean; first: string; count: number } {
  return { many: joined.length > 1, first: joined[0] ?? "", count: joined.length };
}

export function useNotificationWatchers(): void {
  useEffect(() => {
    let previous = new Set(useAppStore.getState().onlinePlayers);
    let pending: string[] = [];
    let timer: ReturnType<typeof setTimeout> | null = null;

    const flush = () => {
      timer = null;
      const joined = pending;
      pending = [];
      if (joined.length === 0) return;
      const state = useAppStore.getState();
      const server = serverLabel(state.runningServer);
      const summary = joinedSummary(joined);
      void notify(
        "playerJoined",
        summary.many
          ? { title: "nt.player.many.title", body: "nt.player.many.body", vars: { server, joined: summary.count, count: state.onlinePlayers.length } }
          : { title: "nt.player.one.title", body: "nt.player.one.body", vars: { server, player: summary.first, count: state.onlinePlayers.length } },
        { key: server, cooldownMs: 15_000 },
      );
    };

    const unsubscribe = useAppStore.subscribe((state) => {
      const current = new Set(state.onlinePlayers);
      for (const player of current) if (!previous.has(player)) pending.push(player);
      previous = current;
      if (pending.length > 0 && timer === null) timer = setTimeout(flush, JOIN_GROUP_MS);
    });
    return () => {
      unsubscribe();
      if (timer) clearTimeout(timer);
    };
  }, []);

  const serverStatus = useAppStore((s) => s.serverStatus);
  useEffect(() => {
    if (serverStatus !== "online") return;
    let cancelled = false;
    const check = async () => {
      const { runningServer, localServers } = useAppStore.getState();
      const info = runningServer ? localServers.find((s) => s.name === runningServer) : null;
      if (!info?.path) return;
      try {
        const free = await invoke<number>("free_disk_bytes", { path: info.path });
        if (!cancelled && free < LOW_DISK_BYTES) {
          void notify("diskLow", { title: "nt.disk.title", body: "nt.disk.body", vars: { server: serverLabel(info.name), size: formatBytes(free) } }, { key: info.name, cooldownMs: 6 * 60 * 60_000 });
        }
      } catch {
        // sem como medir o disco: nada a avisar
      }
    };
    const first = setTimeout(() => void check(), 60_000);
    const interval = setInterval(() => void check(), DISK_CHECK_MS);
    return () => {
      cancelled = true;
      clearTimeout(first);
      clearInterval(interval);
    };
  }, [serverStatus]);
}
