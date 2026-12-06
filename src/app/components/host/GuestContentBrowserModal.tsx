"use client";

import { useEffect, useRef, useState } from "react";
import { motion } from "framer-motion";
import { Image as ImageIcon, Loader2, Search, Sun, X } from "lucide-react";
import { cn } from "@/lib/utils";
import { useT } from "@/i18n";
import { useLockBodyScroll } from "@/lib/useLockBodyScroll";
import { searchPackProjects, type ModrinthSearchHit } from "@/lib/modrinth";
import type { GuestContentKind } from "@/lib/guestContent";

// ============================================================
// GuestContentBrowserModal — busca de texturas ou shaders na Modrinth
// ============================================================
// Abre por cima da aba Conteúdo, como o navegador de mods: busca com um pequeno atraso ao digitar, lista que rola dentro
// do próprio modal e o botão "Adicionar" em cada resultado. Fica aberto depois de adicionar, para o host poder pegar
// vários de uma vez. Quem adiciona (e mostra o progresso) é o GuestContentPanel; aqui só se escolhe.
// ============================================================

interface Props {
  kind: GuestContentKind;
  mcVersion: string;
  onClose: () => void;
  /** Nomes (em minúsculas) do que já está na lista do host, para marcar "Já está na lista". */
  addedNames: Set<string>;
  /** Id do projeto que está sendo baixado agora (ou outra operação do painel), ou null. */
  busyId: string | null;
  /** Resultado do último "Adicionar" (ok ou erro), mostrado aqui porque o modal cobre o painel. */
  message: { tone: "ok" | "error"; text: string } | null;
  onAdd: (hit: ModrinthSearchHit) => void;
}

export function GuestContentBrowserModal({ kind, mcVersion, onClose, addedNames, busyId, message, onAdd }: Props) {
  const { t } = useT();
  useLockBodyScroll(true);
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<ModrinthSearchHit[] | null>(null);
  const [searchError, setSearchError] = useState(false);
  const searchSeq = useRef(0);
  const Icon = kind === "shader" ? Sun : ImageIcon;

  // Busca (com um pequeno atraso ao digitar; respostas atrasadas são descartadas).
  useEffect(() => {
    const seq = ++searchSeq.current;
    setHits(null);
    setSearchError(false);
    const timer = setTimeout(async () => {
      try {
        const r = await searchPackProjects(kind, query, mcVersion);
        if (seq === searchSeq.current) setHits(r.hits);
      } catch {
        if (seq === searchSeq.current) {
          setHits([]);
          setSearchError(true);
        }
      }
    }, query ? 350 : 0);
    return () => clearTimeout(timer);
  }, [kind, query, mcVersion]);

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center p-4">
      <motion.div initial={{ opacity: 0 }} animate={{ opacity: 1 }} exit={{ opacity: 0 }} onClick={onClose} className="absolute inset-0 bg-theme-overlay backdrop-blur-sm" />
      <motion.div
        initial={{ opacity: 0, scale: 0.95, y: 15 }}
        animate={{ opacity: 1, scale: 1, y: 0 }}
        exit={{ opacity: 0, scale: 0.95, y: 15 }}
        transition={{ type: "spring", duration: 0.4 }}
        role="dialog"
        aria-modal="true"
        aria-label={t(kind === "shader" ? "gc.browse.title.shader" : "gc.browse.title.resourcepack")}
        className="relative w-full max-w-2xl max-h-[88vh] flex flex-col bg-theme-card rounded-[2rem] border-theme-card shadow-2xl p-8 z-10 space-y-4"
      >
        <div className="flex items-center justify-between gap-3">
          <div className="flex items-center gap-2.5 min-w-0">
            <div className="w-8 h-8 bg-indigo-100 dark:bg-indigo-800/40 rounded-lg flex items-center justify-center shrink-0"><Icon className="text-indigo-700 dark:text-indigo-300 w-4 h-4" /></div>
            <div className="min-w-0">
              <h3 className="text-xl font-bold text-theme-primary truncate">{t(kind === "shader" ? "gc.browse.title.shader" : "gc.browse.title.resourcepack")}</h3>
              <p className="text-xs text-theme-secondary">{t("gc.browse.subtitle", { mc: mcVersion })}</p>
            </div>
          </div>
          <button type="button" onClick={onClose} aria-label={t("common.close")} className="p-1.5 hover:bg-theme-muted rounded-xl text-theme-secondary hover:text-theme-primary transition-colors cursor-pointer shrink-0"><X className="w-5 h-5" /></button>
        </div>

        <div className="relative">
          <Search className="w-4 h-4 text-theme-secondary absolute left-3 top-1/2 -translate-y-1/2" />
          <input
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t("gc.add.searchPlaceholder")}
            autoFocus
            className="w-full h-11 pl-9 pr-3 border border-theme-card rounded-2xl focus:border-indigo-500 focus:outline-none text-sm text-theme-primary bg-transparent"
          />
        </div>

        {/* Altura fixa: a mensagem aparece e some sem empurrar a lista (ela só ocupa o lugar que já estava reservado). */}
        <div className="h-9 shrink-0" aria-live="polite">
          {message && (
            <p className={cn("h-full flex items-center rounded-xl px-3", message.tone === "ok" ? "bg-emerald-100 dark:bg-emerald-900/30 text-emerald-700 dark:text-emerald-300" : "bg-theme-warning text-amber-800 dark:text-amber-200")}>
              <span className="text-xs line-clamp-2">{message.text}</span>
            </p>
          )}
        </div>

        <div className="flex-1 min-h-0 overflow-y-auto pr-2 custom-scrollbar">
          {hits === null ? (
            <div className="py-10 grid place-items-center text-theme-secondary"><Loader2 className="w-5 h-5 animate-spin" /></div>
          ) : searchError ? (
            <p className="text-xs text-theme-secondary py-6 text-center">{t("gc.add.searchError")}</p>
          ) : hits.length === 0 ? (
            <p className="text-xs text-theme-secondary py-6 text-center">{t("gc.add.noResults")}</p>
          ) : (
            <ul className="divide-y divide-[var(--card-border)]">
              {hits.map((hit) => {
                const already = addedNames.has(hit.title.toLowerCase());
                return (
                  <li key={hit.project_id} className="py-3 flex items-center gap-3">
                    {hit.icon_url ? (
                      // eslint-disable-next-line @next/next/no-img-element
                      <img src={hit.icon_url} alt="" className="w-11 h-11 rounded-xl object-cover shrink-0" />
                    ) : (
                      <span className="w-11 h-11 rounded-xl bg-theme-muted grid place-items-center text-theme-secondary shrink-0"><Icon className="w-4 h-4" /></span>
                    )}
                    <div className="min-w-0 flex-1">
                      <p className="text-sm font-bold text-theme-primary truncate">{hit.title}</p>
                      <p className="text-xs text-theme-secondary line-clamp-2">{hit.description}</p>
                    </div>
                    <button
                      type="button"
                      onClick={() => onAdd(hit)}
                      disabled={busyId !== null || already}
                      className={cn(
                        "px-3.5 h-9 rounded-xl text-xs font-bold whitespace-nowrap cursor-pointer",
                        already ? "bg-theme-muted text-theme-secondary" : "bg-indigo-600 text-white hover:bg-indigo-700 disabled:opacity-60",
                      )}
                    >
                      {already ? t("gc.add.alreadyHere") : busyId === hit.project_id ? t("gc.add.installing") : t("gc.add.install")}
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </motion.div>
    </div>
  );
}
