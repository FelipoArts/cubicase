// ============================================================
// Backup automático do mundo (baseado em regras, sem IA)
// ============================================================
// Parada normal do servidor, crash e o "backup de segurança" periódico agora são feitos pelo Rust
// (src-tauri/src/auto_backup.rs), para funcionarem com a janela escondida ou fechada no tray (ver
// plans/tray-leve-plan.md). Daqui o app só:
//   - copia as preferências para o Rust (pushAutoBackupSettings);
//   - AVISA quando o Rust fez um backup (reportAutoBackupEvent: diagnóstico + notificação do Windows);
//   - espera o backup do Rust terminar antes de mexer na pasta do servidor (waitForPendingBackup).
// `maybeBackupWorld` continua aqui para o backup "antes de remover mods", que nasce de uma ação da pessoa
// (os motivos stop/crash/safety-net dele não são mais chamados pelo app, mas as regras valem as mesmas do Rust).
//
// Pula o backup quando o mundo não mudou desde o último (comparando o
// timestamp do comando `world_last_modified`), exceto em crash — aí sempre
// tenta, já que é o momento mais importante de ter uma cópia recente.
// ============================================================

import { invoke } from "@tauri-apps/api/core";
import { pushDiagnostic } from "@/app/diagnostics";
import { t } from "@/i18n";
import { getBackupsDir } from "@/lib/server";
import { accessDeniedText, isAccessDeniedError } from "@/lib/accessDenied";

interface BackupInfo {
  file_name: string;
  size_bytes: number;
  created_at: string;
  /** "pre_reset" / "pre_restore" = cópia de segurança feita antes de resetar/restaurar o mundo. */
  kind?: string;
}

export type AutoBackupReason = "stop" | "crash" | "safety-net" | "before-mods";

export interface AutoBackupOptions {
  enabled: boolean;
  retentionCount: number;
}

// Função (não constante) para respeitar o idioma no momento do backup.
const reasonLabel = (reason: AutoBackupReason): string =>
  t(
    reason === "stop" ? "backup.reason.stop"
      : reason === "crash" ? "backup.reason.crash"
      : reason === "before-mods" ? "backup.reason.beforeMods"
      : "backup.reason.safetyNet",
  );

// Último `world_last_modified` que já gerou um backup, por servidor — em
// memória, só dura a sessão do app (reiniciar o app no máximo gera um
// backup a mais, nunca um a menos).
const lastBackedUpMtime = new Map<string, string>();
// Evita rodar dois backups do mesmo servidor ao mesmo tempo se dois
// gatilhos disparam quase juntos (ex: crash bem na hora do safety-net), E
// deixa outro código (ex: renameServer, antes de mexer na pasta) esperar um
// backup em andamento terminar — ver waitForPendingBackup. Guarda a própria
// Promise (não só um marcador), pra dar pra esperar por ela de fora.
const inFlight = new Map<string, Promise<void>>();

/**
 * Depois de um backup "antes de mexer em mods", um segundo logo em seguida só guardaria o mesmo mundo de novo (tirar
 * vários mods de uma vez, um por um). Dentro desta janela, o primeiro já vale para os outros.
 */
export const BEFORE_MODS_WINDOW_MS = 15 * 60_000;
const lastBeforeModsAt = new Map<string, number>();

export function shouldSkipBeforeMods(lastAt: number | undefined, now: number): boolean {
  return lastAt !== undefined && now - lastAt < BEFORE_MODS_WINDOW_MS;
}

/**
 * Tirar o mod só pode estragar o mundo se o servidor o CARREGA e ele não é só de cliente: um mod só de cliente não
 * cria blocos nem itens, e um já desativado não está em uso (quando foi desativado, o backup já foi feito).
 */
export function removalNeedsBackup(targets: { enabled: boolean; clientOnly: boolean }[]): boolean {
  return targets.some((t) => t.enabled && !t.clientOnly);
}

/**
 * Espera qualquer backup automático em andamento para `serverDir` terminar.
 * Existe porque o backup de "parada/crash" é disparado sem `await` (ver
 * listener de "minecraft-status-changed" em page.tsx) bem no mesmo instante
 * em que a UI libera ações como renomear o servidor — sem isso, era possível
 * renomear a pasta ENQUANTO esse backup ainda estava lendo/zipando ela,
 * corrompendo ou falhando aquele backup específico (não o mundo em si).
 * Resolve na hora se não houver nada em andamento.
 */
export async function waitForPendingBackup(serverDir: string): Promise<void> {
  await (inFlight.get(serverDir) ?? Promise.resolve());
  // O backup de parada/crash/segurança é do Rust: espera ele também (no máximo ~3 min, para nunca travar a ação).
  for (let i = 0; i < 600; i += 1) {
    const busy = await invoke<boolean>("auto_backup_busy").catch(() => false);
    if (!busy) return;
    await new Promise((resolve) => setTimeout(resolve, 300));
  }
}

/** Copia as preferências de backup para o Rust, que faz os backups automáticos mesmo sem a interface viva. */
export function pushAutoBackupSettings(s: { autoBackupEnabled: boolean; backupRetentionCount: number; backupSafetyNetIntervalHours: number }): Promise<void> {
  return invoke<void>("set_auto_backup_settings", {
    enabled: s.autoBackupEnabled,
    retentionCount: Math.max(0, Math.floor(s.backupRetentionCount)),
    safetyNetHours: Math.max(0, Math.floor(s.backupSafetyNetIntervalHours)),
  }).catch(() => {});
}

function reportBackupDone(serverName: string, reason: AutoBackupReason): void {
  pushDiagnostic({
    level: "info",
    source: t("backup.source"),
    title: t("backup.created.title"),
    message: t("backup.created.message", { reason: reasonLabel(reason) }),
  });
  // A notificação do Windows ("Backup concluído") dos backups automáticos é do Rust (notifier.rs); o de antes de mexer em
  // mods nunca avisa, porque a pessoa já está de olho.
}

function reportBackupFailed(serverName: string, reason: AutoBackupReason, backupsDir: string, err: unknown): void {
  // Melhor esforço: em crash o mundo pode estar num estado ruim para zipar, não é um erro que mereça alarmar como "error".
  // Bloqueio do Windows (Acesso controlado a pastas): explica o motivo em vez do erro cru.
  const denied = isAccessDeniedError(err) ? accessDeniedText(backupsDir) : null;
  pushDiagnostic({
    level: "warning",
    source: t("backup.source"),
    title: denied?.title ?? t("backup.failed.title"),
    message: denied?.message ?? String(err),
    detail: denied ? String(err) : undefined,
  });
  // O aviso do Windows ("O backup falhou") dos backups automáticos também é do Rust (notifier.rs).
}

/** Motivos que o Rust informa no evento `world-backup` do backup automático. */
const AUTO_REASONS: AutoBackupReason[] = ["stop", "crash", "safety-net"];

/** O Rust fez (ou tentou) um backup automático: avisa do mesmo jeito que antes, quando a interface está viva. */
export async function reportAutoBackupEvent(ev: { state: string; serverName: string; reason?: string | null; error?: string | null }): Promise<void> {
  if (ev.state === "started") return;
  const reason = AUTO_REASONS.find((r) => r === ev.reason) ?? "stop";
  if (ev.state === "finished") {
    reportBackupDone(ev.serverName, reason);
    return;
  }
  const backupsDir = await getBackupsDir(ev.serverName).catch(() => "");
  reportBackupFailed(ev.serverName, reason, backupsDir, ev.error ?? "?");
}

/**
 * Gera um backup automático do mundo em `serverDir`, se fizer sentido:
 * respeita `options.enabled`, pula se nada mudou desde o último backup
 * (exceto em crash), e poda backups antigos além de `options.retentionCount`
 * depois de um backup bem-sucedido.
 */
export function maybeBackupWorld(
  serverDir: string,
  serverName: string,
  reason: AutoBackupReason,
  options: AutoBackupOptions,
): Promise<void> {
  if (!options.enabled || !serverDir) return Promise.resolve();
  if (reason === "before-mods" && shouldSkipBeforeMods(lastBeforeModsAt.get(serverDir), Date.now())) return Promise.resolve();
  if (inFlight.has(serverDir)) return inFlight.get(serverDir)!;

  // Registrado de forma síncrona (nenhum `await` entre o `has()` acima e
  // este `set()`) — evita duas chamadas quase simultâneas passarem pela
  // checagem juntas antes de qualquer uma marcar "em andamento".
  const run = (async () => {
    try {
      const currentMtime = await invoke<string | null>("world_last_modified", { serverDir }).catch(() => null);
      if (!currentMtime) return; // mundo ainda não existe (servidor nunca chegou a rodar) — nada pra fazer backup

      if (reason !== "crash" && lastBackedUpMtime.get(serverDir) === currentMtime) {
        return; // nada mudou desde o último backup — não gera zip à toa
      }

      const backupsDir = await getBackupsDir(serverName);
      try {
        await invoke("backup_world", { serverDir, backupsDir });
        lastBackedUpMtime.set(serverDir, currentMtime);
        if (reason === "before-mods") lastBeforeModsAt.set(serverDir, Date.now());
        reportBackupDone(serverName, reason);
      } catch (err) {
        reportBackupFailed(serverName, reason, backupsDir, err);
        return;
      }

      await pruneOldBackups(serverDir, backupsDir, options.retentionCount);
    } finally {
      inFlight.delete(serverDir);
    }
  })();

  inFlight.set(serverDir, run);
  return run;
}

/**
 * Apaga os backups mais antigos além de `retentionCount`. A retenção conta
 * os backups da pasta, inclusive os manuais (o botão "Backup agora"
 * usa o mesmo `backup_world`) — os arquivos não carregam metadado de origem.
 */
async function pruneOldBackups(serverDir: string, backupsDir: string, retentionCount: number): Promise<void> {
  if (retentionCount <= 0) return; // <=0 desativa a poda, não apaga tudo
  try {
    // Inclui os backups de segurança (antes de resetar/restaurar): contam no limite "Manter últimos N backups"
    // como qualquer outro, e os mais antigos saem quando passa do limite.
    const backups = await invoke<BackupInfo[]>("list_world_backups", { serverDir, backupsDir });
    const surplus = backups.slice(retentionCount); // já vem ordenado do mais novo pro mais antigo
    for (const backup of surplus) {
      await invoke("delete_world_backup", { backupsDir, fileName: backup.file_name }).catch(() => {});
    }
  } catch {
    // Poda é best-effort — não deve quebrar o fluxo de backup em si.
  }
}
