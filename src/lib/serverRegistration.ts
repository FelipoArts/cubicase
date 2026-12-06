import { invoke } from "@tauri-apps/api/core";
import { fetch } from "@tauri-apps/plugin-http";
import { t } from "@/i18n";
import { generateShortCode } from "@/lib/shortCode";
import { updateStoredShortCode, type ServerInfo } from "@/lib/server";

// ============================================================
// Registro do servidor na central do Cubicase, sem precisar ligá-lo
// ============================================================
// Link de convite personalizado, endereço no Minecraft, ícone, aparência e Discord moram na central (o Worker), e a
// central só conhece um servidor depois de ele ser REGISTRADO. Isso acontecia só quando o servidor ligava pela
// primeira vez, e antes disso as Configurações respondiam "Servidor não encontrado". Agora as Configurações registram o
// servidor na hora (se houver internet), e, quando não dá, dizem o motivo.
// ============================================================

const API_BASE = "https://cubeforge-api.cubeforge.workers.dev";

export type RegistrationFailure = "offline" | "rejected";

export class RegistrationError extends Error {
  constructor(public readonly kind: RegistrationFailure, message: string) {
    super(message);
    this.name = "RegistrationError";
  }
}

/** Códigos que já sabemos que existem na central (evita perguntar de novo a cada abertura da tela). */
const known = new Set<string>();

/** true: a central conhece o servidor. false: não conhece. null: não deu para perguntar (sem internet ou central fora). */
export async function isRegisteredOnCentral(shortCode: string): Promise<boolean | null> {
  if (known.has(shortCode)) return true;
  try {
    const res = await fetch(`${API_BASE}/api/v1/servers/${encodeURIComponent(shortCode)}`);
    if (res.ok) {
      known.add(shortCode);
      return true;
    }
    return res.status === 404 ? false : null;
  } catch {
    return null;
  }
}

const TYPE_LABELS: Record<string, string> = { vanilla: "Vanilla", neoforge: "NeoForge", forge: "Forge", fabric: "Fabric", paper: "Paper" };

export interface RegistrationResult {
  shortCode: string;
  /** O servidor ainda não tinha código (importado de fora): um foi criado e gravado agora. */
  newCode: boolean;
  /** O servidor acabou de ser registrado agora (antes a central não o conhecia). */
  justRegistered: boolean;
}

/**
 * Garante que a central conhece o servidor: cria o código se faltar, pergunta se já existe e, se não, registra agora.
 * Lança `RegistrationError` com o motivo (em texto para o usuário) se não conseguir.
 */
export async function ensureServerRegistered(info: ServerInfo): Promise<RegistrationResult> {
  let shortCode = info.shortCode;
  let newCode = false;
  if (!shortCode) {
    shortCode = generateShortCode();
    await updateStoredShortCode(info.path, shortCode);
    newCode = true;
  }

  const registered = await isRegisteredOnCentral(shortCode);
  if (registered === true) return { shortCode, newCode, justRegistered: false };
  if (registered === null) throw new RegistrationError("offline", t("reg.err.offline"));

  const version = info.version || "1.20.1";
  try {
    await invoke("register_server_now", {
      name: info.name,
      version,
      serverType: info.serverType || "vanilla",
      description: info.description || t("app.defaultDescription", { type: TYPE_LABELS[info.serverType || "vanilla"] ?? info.serverType, version }),
      shortCode,
      forgeVersion: info.forgeVersion ?? null,
      modLoaderVersion: info.modLoaderVersion ?? null,
      serverDir: info.path,
    });
  } catch (err) {
    // Se a central nem responde agora, o motivo é a conexão; se responde e recusou, mostra o que ela disse.
    if ((await isRegisteredOnCentral(shortCode)) === null) throw new RegistrationError("offline", t("reg.err.offline"));
    throw new RegistrationError("rejected", t("reg.err.rejected", { error: String(err) }));
  }
  known.add(shortCode);
  return { shortCode, newCode, justRegistered: true };
}

/** Só para os testes. */
export function resetRegistrationMemory(): void {
  known.clear();
}
