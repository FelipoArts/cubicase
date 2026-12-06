"use client";

import { FolderOpen, Trash2 } from "lucide-react";
import { ServerSettingsForm } from "@/app/components/host/ServerSettingsForm";
import { ServerManagePanel } from "@/app/components/host/ServerManagePanel";
import { DiscordCard } from "@/app/components/host/DiscordCard";
import type { HostController } from "@/app/components/host/useHostController";
import { useServerRegistration } from "@/app/components/host/useServerRegistration";
import { Card, MiniButton, Notice } from "../ui";

// Aba de configurações do servidor: nome, ícone, motd, modo de jogo, dificuldade, jogadores, porta, memória, link de
// convite, endereço no Minecraft, Discord... Abaixo: versão/atualização, pasta e exclusão. O menu lateral e o modal do
// Plus levam para cá (ver hostNav.ts).
export function SettingsTab({ c }: { c: HostController }) {
  const { t, serverInfo, selectedServer, serverStatus, serverDir, localServers, importedServerPaths } = c;
  // Registra o servidor na central ao abrir (se houver internet): link, endereço, ícone, aparência e Discord dependem disso.
  const registration = useServerRegistration(serverInfo ?? null, () => void c.handleConfigSaved());
  if (!serverInfo || !selectedServer) return null;
  const centralReady = registration.state === "ready";
  const shortCode = registration.shortCode ?? serverInfo.shortCode ?? null;
  const stopped = serverStatus === "offline" || serverStatus === "crashed";

  return (
    <div className="space-y-5">
      {registration.state === "checking" && <p className="text-xs text-theme-secondary">{t("reg.notice.checking")}</p>}
      {(registration.state === "offline" || registration.state === "rejected") && (
        <Notice
          tone="warning"
          action={
            <button
              type="button"
              onClick={registration.retry}
              className="px-3 h-8 rounded-lg bg-indigo-600 text-white text-xs font-bold hover:bg-indigo-700 cursor-pointer whitespace-nowrap"
            >
              {t("reg.notice.retry")}
            </button>
          }
        >
          <p className="font-bold">{t("reg.notice.title")}</p>
          <p className="mt-0.5">{t("reg.notice.options")}</p>
          {registration.reason && <p className="mt-1">{registration.reason}</p>}
        </Notice>
      )}
      <ServerSettingsForm
        serverDir={serverInfo.path}
        serverName={serverInfo.name}
        isImported={importedServerPaths.some((p: string) => p.toLowerCase() === serverInfo.path.toLowerCase())}
        existingServerNames={localServers.filter((s) => s.path !== serverInfo.path).map((s) => s.name)}
        shortCode={shortCode}
        centralReady={centralReady}
        centralReason={registration.reason}
        centralChecking={registration.state === "checking"}
        serverStatus={serverStatus}
        onSaved={() => c.handleConfigSaved()}
        onInviteChanged={c.refreshInviteSlug}
        onRenamed={(result) => c.handleServerRenamed(serverInfo.path, result)}
      />

      <ServerManagePanel
        key={`version-${serverInfo.path}`}
        section="version"
        serverDir={serverInfo.path}
        serverName={serverInfo.name}
        serverType={serverInfo.serverType}
        serverStatus={serverStatus}
        mcVersion={serverInfo.version}
        serverInfo={serverInfo}
        onServerUpgraded={() => c.handleServerUpgraded(serverInfo.path)}
      />

      <DiscordCard key={`discord-${serverInfo.path}`} shortCode={centralReady ? shortCode : null} unavailableReason={centralReady || registration.state === "checking" ? null : registration.reason} />

      <Card title={t("nui.settings.storage")} hint={t("nui.settings.storageHint")}>
        <div className="flex items-center gap-2">
          <p className="flex-1 min-w-0 text-xs font-mono text-theme-secondary truncate bg-theme-muted p-2.5 rounded-lg border border-theme-card" title={serverDir || ""}>{serverDir || t("config.loading")}</p>
          <MiniButton onClick={c.handleSelectDir} title={t("host.params.pickDir")}><FolderOpen className="w-3.5 h-3.5" />{t("nui.settings.change")}</MiniButton>
        </div>
      </Card>

      <Card title={t("nui.settings.delete")} className="border-rose-500/30">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <p className="text-sm text-theme-secondary max-w-xl">{t("nui.settings.deleteHint")}</p>
          <MiniButton tone="danger" disabled={!stopped || c.isDeletingServer === selectedServer} onClick={(e) => c.handleDeleteServer(selectedServer, e)}>
            <Trash2 className="w-3.5 h-3.5" />{t("serverList.delete")}
          </MiniButton>
        </div>
      </Card>
    </div>
  );
}
