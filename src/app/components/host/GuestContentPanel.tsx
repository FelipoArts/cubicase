"use client";

import { useState } from "react";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { Image as ImageIcon, Loader2, Plus, Search, Sun, Trash2, Upload } from "lucide-react";
import { cn } from "@/lib/utils";
import { useT } from "@/i18n";
import { Card, Notice } from "@/app/shell/ui";
import { Switch } from "@/app/components/Switch";
import { formatBytes } from "@/lib/modSync";
import { getPackVersions, type ModrinthSearchHit } from "@/lib/modrinth";
import { GuestContentBrowserModal } from "@/app/components/host/GuestContentBrowserModal";
import { AnimatePresence } from "framer-motion";
import {
  addContentFromFile,
  addContentFromModrinth,
  contentDisplayName,
  contentKey,
  removeContent,
  setContentDefault,
  type GuestContentEntry,
  type GuestContentKind,
} from "@/lib/guestContent";

// ============================================================
// GuestContentPanel — texturas ou shaders que o host oferece aos convidados
// ============================================================
// Aba Conteúdo > Texturas / Shaders. Cada item mostra para quem vai ("Convidados"), de onde veio e se já entra ativado.
// Adiciona-se da Modrinth (busca) ou por arquivo .zip. Qual mod de shaders o jogador usa (Iris, Oculus ou outro) é
// escolha dele, na aba Mods: o Cubicase não presume nem avisa. Ver guestContent.ts.
// ============================================================

interface Props {
  serverDir: string;
  mcVersion: string;
  kind: GuestContentKind;
  entries: GuestContentEntry[];
  names: Record<string, string>;
  /** Recarrega a lista depois de qualquer mudança. */
  onChanged: () => Promise<void> | void;
}

/** Acima disto a lista ganha o campo de filtro. */
const LIST_FILTER_AFTER = 8;

const errText = (err: unknown) => (typeof err === "string" ? err : err instanceof Error ? err.message : String(err));

export function GuestContentPanel({ serverDir, mcVersion, kind, entries, names, onChanged }: Props) {
  const { t } = useT();
  const items = entries.filter((e) => e.kind === kind);
  // Lista grande: rola dentro do cartão e, passando de LIST_FILTER_AFTER itens, ganha um campo para filtrar.
  const [filter, setFilter] = useState("");
  const [message, setMessage] = useState<{ tone: "ok" | "error"; text: string } | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [browsing, setBrowsing] = useState(false);
  const run = async (id: string, work: () => Promise<string | void>) => {
    setBusyId(id);
    setMessage(null);
    try {
      const okText = await work();
      await onChanged();
      if (okText) setMessage({ tone: "ok", text: okText });
    } catch (err) {
      setMessage({ tone: "error", text: fileErrorText(errText(err), t) });
    } finally {
      setBusyId(null);
    }
  };

  const addFromModrinth = (hit: ModrinthSearchHit) =>
    run(hit.project_id, async () => {
      const versions = await getPackVersions(hit.project_id, mcVersion, kind);
      const v = versions[0];
      if (!v) throw new Error(t("packs.noVersion", { mc: mcVersion }));
      await addContentFromModrinth(serverDir, kind, v, hit.title);
      return t("gc.add.added", { name: hit.title });
    });

  const addFromFile = async () => {
    const picked = await openFileDialog({ multiple: false, filters: [{ name: "ZIP", extensions: ["zip"] }] });
    if (typeof picked !== "string") return;
    await run("file", async () => {
      const name = await addContentFromFile(serverDir, kind, picked);
      return t("gc.add.added", { name: contentDisplayName(name) });
    });
  };

  const toggleDefault = (entry: GuestContentEntry) =>
    run(`def-${entry.filename}`, async () => {
      await setContentDefault(serverDir, kind, entry.filename, !entry.default_on);
    });

  const remove = (entry: GuestContentEntry) =>
    run(`rm-${entry.filename}`, async () => {
      await removeContent(serverDir, kind, entry.filename);
    });

  const Icon = kind === "shader" ? Sun : ImageIcon;
  const needle = filter.trim().toLowerCase();
  const visibleItems = needle
    ? items.filter((e) => (names[contentKey(kind, e.filename)] ?? contentDisplayName(e.filename)).toLowerCase().includes(needle))
    : items;
  const addedNames = new Set(items.map((i) => (names[contentKey(kind, i.filename)] ?? contentDisplayName(i.filename)).toLowerCase()));

  return (
    <div className="space-y-4">
      <p className="text-xs text-theme-secondary">{t(kind === "shader" ? "gc.intro.shader" : "gc.intro.resourcepack")}</p>

      {message && <Notice tone={message.tone === "ok" ? "info" : "danger"}>{message.text}</Notice>}

      <Card>
        {items.length > LIST_FILTER_AFTER && (
          <div className="relative mb-3">
            <Search className="w-4 h-4 text-theme-secondary absolute left-3 top-1/2 -translate-y-1/2" />
            <input
              type="text"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              placeholder={t("gc.list.filter")}
              className="w-full h-9 pl-9 pr-3 border border-theme-card rounded-xl focus:border-indigo-500 focus:outline-none text-sm text-theme-primary bg-transparent"
            />
          </div>
        )}
        {items.length === 0 ? (
          <div className="py-6 text-center space-y-1">
            <div className="mx-auto w-10 h-10 rounded-xl bg-theme-muted grid place-items-center text-theme-secondary"><Icon className="w-5 h-5" /></div>
            <p className="text-sm font-bold text-theme-primary">{t(kind === "shader" ? "gc.empty.shader.title" : "gc.empty.resourcepack.title")}</p>
            <p className="text-xs text-theme-secondary">{t(kind === "shader" ? "gc.empty.shader.text" : "gc.empty.resourcepack.text")}</p>
          </div>
        ) : (
          <ul className="divide-y divide-[var(--card-border)] max-h-[26rem] overflow-y-auto pr-2 custom-scrollbar">
            {visibleItems.length === 0 && <li className="py-6 text-center text-xs text-theme-secondary">{t("gc.list.noMatch")}</li>}
            {visibleItems.map((entry) => {
              const name = names[contentKey(kind, entry.filename)] ?? contentDisplayName(entry.filename);
              return (
                <li key={entry.filename} className="py-3 flex items-center gap-3 flex-wrap">
                  <span className="w-9 h-9 rounded-xl bg-theme-muted grid place-items-center text-theme-secondary shrink-0"><Icon className="w-4 h-4" /></span>
                  <div className="min-w-0 flex-1">
                    <p className="text-sm font-bold text-theme-primary truncate">{name}</p>
                    <p className="text-xs text-theme-secondary">
                      {entry.source === "modrinth" ? t("gc.item.sourceModrinth") : t("gc.item.sourceFile")} · {formatBytes(entry.size_bytes)}
                    </p>
                  </div>
                  <span className="text-[10px] font-bold uppercase tracking-wide px-2 py-0.5 rounded-md bg-emerald-100 dark:bg-emerald-900/30 text-emerald-700 dark:text-emerald-300">
                    {t("gc.item.guests")}
                  </span>
                  <label className="flex items-center gap-2 text-xs text-theme-secondary" title={t("gc.item.activeOnJoinTitle")}>
                    {t("gc.item.activeOnJoin")}
                    <Switch checked={entry.default_on} onChange={() => void toggleDefault(entry)} disabled={busyId !== null} />
                  </label>
                  <button
                    type="button"
                    onClick={() => void remove(entry)}
                    disabled={busyId !== null}
                    title={t("gc.item.remove")}
                    aria-label={t("gc.item.remove")}
                    className="p-2 rounded-lg text-theme-secondary hover:text-rose-600 hover:bg-theme-muted disabled:opacity-50 cursor-pointer"
                  >
                    {busyId === `rm-${entry.filename}` ? <Loader2 className="w-4 h-4 animate-spin" /> : <Trash2 className="w-4 h-4" />}
                  </button>
                </li>
              );
            })}
          </ul>
        )}

        <div className="flex flex-wrap gap-2 mt-4">
          <button
            type="button"
            onClick={() => { setMessage(null); setBrowsing(true); }}
            className="inline-flex items-center gap-2 px-3.5 h-9 rounded-xl text-xs font-bold bg-indigo-600 text-white hover:bg-indigo-700 cursor-pointer"
          >
            <Plus className="w-3.5 h-3.5" />
            {t("gc.add.modrinth")}
          </button>
          <button
            type="button"
            onClick={() => void addFromFile()}
            disabled={busyId !== null}
            className="inline-flex items-center gap-2 px-3.5 h-9 rounded-xl text-xs font-bold bg-theme-muted border border-theme-card hover:border-indigo-400 disabled:opacity-50 cursor-pointer"
          >
            {busyId === "file" ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Upload className="w-3.5 h-3.5" />}
            {t("gc.add.file")}
          </button>
        </div>
      </Card>

      <AnimatePresence>
        {browsing && (
          <GuestContentBrowserModal
            key="browser"
            kind={kind}
            mcVersion={mcVersion}
            onClose={() => setBrowsing(false)}
            addedNames={addedNames}
            busyId={busyId}
            message={message}
            onAdd={(hit) => void addFromModrinth(hit)}
          />
        )}
      </AnimatePresence>
    </div>
  );
}

/** Códigos do Rust viram texto para o host. */
function fileErrorText(raw: string, t: ReturnType<typeof useT>["t"]): string {
  if (raw.includes("NOT_A_ZIP")) return t("gc.err.notZip");
  if (raw.includes("INVALID_SIZE")) return t("gc.err.size");
  if (raw.includes("INVALID_FILE")) return t("gc.err.invalid");
  return t("gc.err.generic", { error: raw });
}
