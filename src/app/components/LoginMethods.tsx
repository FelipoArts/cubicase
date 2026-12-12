"use client";

import { useCallback, useEffect, useState } from "react";
import { Loader2 } from "lucide-react";
import { useT } from "@/i18n";
import { getIdentities, startLinkIdentity, unlinkLoginMethod } from "@/lib/auth";
import { buildMethodRows, methodErrorKind, type LoginProvider, type MethodRow, type MethodErrorKind } from "@/lib/loginMethods";
import type { UserIdentity } from "@supabase/supabase-js";

// ============================================================
// LoginMethods — "Formas de entrar": vincular e desvincular Google e Discord da conta
// ============================================================
// A pessoa entra por um jeito e pode vincular os outros à MESMA conta (em vez de criar uma conta nova ao entrar por
// outro provedor). O login termina no navegador; ao voltar para o app, a lista se atualiza sozinha.
// ============================================================

const LABEL_KEY = {
  google: "settings.account.methods.google",
  discord: "settings.account.methods.discord",
  email: "settings.account.methods.email",
} as const;

const ERROR_KEY = {
  conflict: "settings.account.methods.err.conflict",
  single: "settings.account.methods.err.single",
  session: "settings.account.methods.err.session",
  rate: "settings.account.methods.err.rate",
  provider: "settings.account.methods.err.provider",
  offline: "settings.account.methods.err.offline",
} as const;

export function LoginMethods() {
  const { t } = useT();
  const [identities, setIdentities] = useState<UserIdentity[] | null>(null);
  const [busy, setBusy] = useState<LoginProvider | null>(null);
  const [waiting, setWaiting] = useState<LoginProvider | null>(null);
  const [confirming, setConfirming] = useState<LoginProvider | null>(null);
  const [error, setError] = useState<string | null>(null);

  /** Texto para a falha: a explicação própria quando conhecemos o motivo; senão o texto original do erro. */
  const explain = (err: unknown, fallbackKey: "settings.account.methods.linkError" | "settings.account.methods.unlinkError"): string | null => {
    const kind: MethodErrorKind = methodErrorKind(err);
    if (kind === "gone") { refresh(); return null; } // já não existe: só atualiza a lista
    if (kind !== "other") return t(ERROR_KEY[kind]);
    return t(fallbackKey, { error: err instanceof Error ? err.message : String(err) });
  };

  const refresh = useCallback(() => { void getIdentities().then(setIdentities); }, []);

  useEffect(() => {
    refresh();
    // Voltar do navegador (depois de vincular) traz o foco de volta ao app: confere de novo.
    const onFocus = () => { refresh(); };
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, [refresh]);

  // Quando a nova forma de entrar aparece, o "aguardando" some.
  useEffect(() => {
    if (waiting && identities?.some((i) => i.provider === waiting)) setWaiting(null);
  }, [identities, waiting]);

  if (identities === null) return null;
  const rows: MethodRow[] = buildMethodRows(identities);

  const link = async (provider: LoginProvider) => {
    if (provider === "email") return;
    setError(null);
    setBusy(provider);
    try {
      await startLinkIdentity(provider);
      setWaiting(provider);
    } catch (err) {
      setError(explain(err, "settings.account.methods.linkError"));
    } finally {
      setBusy(null);
    }
  };

  const unlink = async (provider: LoginProvider) => {
    setError(null);
    setBusy(provider);
    try {
      await unlinkLoginMethod(provider);
      setConfirming(null);
      refresh();
    } catch (err) {
      setConfirming(null);
      setError(explain(err, "settings.account.methods.unlinkError"));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="space-y-2">
      <div>
        <p className="text-xs font-bold text-theme-primary">{t("settings.account.methods.title")}</p>
        <p className="text-[11px] text-theme-secondary">{t("settings.account.methods.hint")}</p>
      </div>
      <ul className="space-y-1.5">
        {rows.map((row) => (
          <li key={row.provider} className="flex items-center justify-between gap-3 rounded-xl border border-theme-card px-3 py-2.5">
            <div className="min-w-0">
              <p className="text-sm font-semibold text-theme-primary">{t(LABEL_KEY[row.provider])}</p>
              <p className="text-[11px] text-theme-secondary truncate">
                {row.linked ? (row.label ?? t("settings.account.methods.linked")) : waiting === row.provider ? t("settings.account.methods.waiting") : t("settings.account.methods.notLinked")}
              </p>
            </div>
            {row.provider !== "email" && !row.linked && (
              <button type="button" onClick={() => void link(row.provider)} disabled={busy !== null} className="h-9 px-3.5 shrink-0 rounded-xl bg-indigo-600 hover:bg-indigo-700 disabled:opacity-50 text-white text-xs font-bold transition-colors cursor-pointer">
                {busy === row.provider ? <Loader2 className="w-4 h-4 animate-spin" /> : t("settings.account.methods.link")}
              </button>
            )}
            {row.linked && row.canUnlink && (
              confirming === row.provider ? (
                <div className="flex items-center gap-1.5 shrink-0">
                  <button type="button" onClick={() => void unlink(row.provider)} disabled={busy !== null} className="h-9 px-3 rounded-xl bg-rose-600 hover:bg-rose-700 disabled:opacity-50 text-white text-xs font-bold transition-colors cursor-pointer">{t("settings.account.methods.unlinkConfirm")}</button>
                  <button type="button" onClick={() => setConfirming(null)} className="h-9 px-3 rounded-xl bg-theme-muted text-theme-secondary text-xs font-bold cursor-pointer">{t("common.cancel")}</button>
                </div>
              ) : (
                <button type="button" onClick={() => setConfirming(row.provider)} disabled={busy !== null} className="h-9 px-3 shrink-0 rounded-xl bg-theme-muted hover:opacity-80 text-theme-secondary text-xs font-bold transition-colors cursor-pointer">{t("settings.account.methods.unlink")}</button>
              )
            )}
            {row.linked && !row.canUnlink && (
              <span className="text-[11px] text-theme-secondary shrink-0 max-w-[40%] text-right">{t("settings.account.methods.onlyOne")}</span>
            )}
          </li>
        ))}
      </ul>
      {error && <p className="text-[11px] text-rose-500">{error}</p>}
    </div>
  );
}
