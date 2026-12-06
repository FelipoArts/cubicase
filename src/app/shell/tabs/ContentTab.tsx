"use client";

import { useCallback, useEffect, useState, type ReactNode } from "react";
import { useT } from "@/i18n";
import { formatBytes } from "@/lib/modSync";
import { countByKind, listGuestContent, readContentNames, type GuestContentEntry, type GuestContentKind } from "@/lib/guestContent";
import { GuestContentPanel } from "@/app/components/host/GuestContentPanel";
import { Card, Segmented } from "../ui";

// ============================================================
// ContentTab — a aba "Conteúdo" do servidor (antes só "Mods")
// ============================================================
// Uma só ideia: tudo o que o servidor e os convidados usam. Mods (o painel de sempre), Texturas e Shaders (o que o host
// quer que o convidado receba em "Preparar e jogar"). O resumo no topo responde "o que o convidado recebe?".
// ============================================================

type Segment = "mods" | GuestContentKind;

interface Props {
  serverDir: string;
  serverType: string;
  mcVersion: string;
  /** O painel de mods já existente (ServerManagePanel). */
  modsPanel: ReactNode;
}

export function ContentTab({ serverDir, serverType, mcVersion, modsPanel }: Props) {
  const { t } = useT();
  const [segment, setSegment] = useState<Segment>("mods");
  const [entries, setEntries] = useState<GuestContentEntry[]>([]);
  const [names, setNames] = useState<Record<string, string>>({});

  const reload = useCallback(async () => {
    try {
      const [list, known] = await Promise.all([listGuestContent(serverDir), readContentNames(serverDir)]);
      setEntries(list);
      setNames(known);
    } catch {
      // sem a lista, o resumo só fica vazio; o painel de mods segue funcionando
    }
  }, [serverDir]);

  useEffect(() => {
    void reload();
  }, [reload]);

  const counts = countByKind(entries);
  const totalBytes = entries.reduce((sum, e) => sum + e.size_bytes, 0);
  const summary = [
    counts.resourcepack > 0 ? t("gc.count.texture", { count: counts.resourcepack }) : null,
    counts.shader > 0 ? t("gc.count.shader", { count: counts.shader }) : null,
  ].filter((s): s is string => s !== null);

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <Segmented<Segment>
          value={segment}
          onChange={setSegment}
          options={[
            { id: "mods", label: t("gc.seg.mods") },
            { id: "resourcepack", label: t("gc.seg.resourcepack"), count: counts.resourcepack },
            { id: "shader", label: t("gc.seg.shader"), count: counts.shader },
          ]}
        />
      </div>

      {segment !== "mods" && (
        <Card>
          <p className="text-[11px] font-bold uppercase tracking-wider text-theme-secondary">{t("gc.summary.title")}</p>
          <p className="text-sm font-bold text-theme-primary mt-1">
            {summary.length > 0 ? t("gc.summary.value", { items: summary.join(" · "), size: formatBytes(totalBytes) }) : t("gc.summary.none")}
          </p>
        </Card>
      )}

      {segment === "mods" ? (
        modsPanel
      ) : (
        <GuestContentPanel
          key={segment}
          serverDir={serverDir}
          mcVersion={mcVersion}
          kind={segment}
          entries={entries}
          names={names}
          onChanged={reload}
        />
      )}
    </div>
  );
}
