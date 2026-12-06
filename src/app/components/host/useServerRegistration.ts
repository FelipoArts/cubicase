"use client";

import { useCallback, useEffect, useState } from "react";
import type { ServerInfo } from "@/lib/server";
import { ensureServerRegistered, RegistrationError } from "@/lib/serverRegistration";
import { syncServerIcon } from "@/lib/serverIconSync";

// ============================================================
// useServerRegistration — registra o servidor na central ao abrir as Configurações
// ============================================================
// Antes, link de convite, endereço, ícone, aparência e Discord só funcionavam depois de o servidor ligar uma vez. Agora o
// registro acontece aqui, na hora (se houver internet). Se não der, o motivo vai para a tela, que o mostra no lugar do
// erro seco "Servidor não encontrado". Ver serverRegistration.ts.
// ============================================================

export type RegistrationUiState = "checking" | "ready" | "offline" | "rejected";

export interface ServerRegistrationUi {
  state: RegistrationUiState;
  /** Por que não está pronto (texto para o usuário), quando `state` é "offline" ou "rejected". */
  reason: string | null;
  /** O código que vale para este servidor (pode ter sido criado agora). null enquanto não houver. */
  shortCode: string | null;
  retry: () => void;
}

/** `onNewCode`: o servidor ganhou um código agora (era um importado sem código); quem chama relê a lista de servidores. */
export function useServerRegistration(info: ServerInfo | null, onNewCode?: () => void): ServerRegistrationUi {
  const [state, setState] = useState<RegistrationUiState>("checking");
  const [reason, setReason] = useState<string | null>(null);
  const [shortCode, setShortCode] = useState<string | null>(info?.shortCode ?? null);
  const [attempt, setAttempt] = useState(0);
  const path = info?.path ?? null;

  useEffect(() => {
    if (!info) return;
    let cancelled = false;
    setState("checking");
    setReason(null);
    (async () => {
      try {
        const result = await ensureServerRegistered(info);
        if (cancelled) return;
        setShortCode(result.shortCode);
        setState("ready");
        if (result.newCode) onNewCode?.();
        // Recém-registrado: o ícone que o servidor já tinha ainda não está na central.
        if (result.justRegistered) void syncServerIcon(info.path, result.shortCode, { force: true });
      } catch (err) {
        if (cancelled) return;
        setState(err instanceof RegistrationError && err.kind === "offline" ? "offline" : "rejected");
        setReason(err instanceof Error ? err.message : String(err));
      }
    })();
    return () => {
      cancelled = true;
    };
    // O servidor é identificado pela pasta; `info` muda de referência a cada leitura da lista.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [path, attempt]);

  const retry = useCallback(() => setAttempt((n) => n + 1), []);
  return { state, reason, shortCode, retry };
}
