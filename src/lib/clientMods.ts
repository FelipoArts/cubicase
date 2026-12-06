import { join } from "@tauri-apps/api/path";
import { exists, readTextFile, writeTextFile, remove } from "@tauri-apps/plugin-fs";

// ============================================================
// Mods só de cliente (desativados no servidor, mas necessários ao convidado)
// ============================================================
// Mods de sombras, minimapa, tela F3 etc. só funcionam no jogo do jogador: num servidor eles são inúteis e podem
// derrubá-lo na subida, então o Cubicase os DESATIVA no servidor (arquivo `.jar.disabled`). Mas o convidado precisa
// deles para entrar com o mesmo conjunto de mods que o host. Esta lista guarda, por servidor, quais mods foram
// desativados POR SEREM só de cliente (um mod que o host desligou por outro motivo não entra aqui e não vai para
// o convidado). O Rust lê o mesmo arquivo para incluí-los em "Preparar e jogar" — ver CLIENT_MODS_FILE em lib.rs.
// ============================================================

export const CLIENT_MODS_FILE = "cubicase-client-mods.json";

interface ClientModsFile {
  version: 1;
  /** Nomes dos .jar SEM o sufixo ".disabled". */
  mods: string[];
}

/** "betterf3.jar.disabled" -> "betterf3.jar". */
export const baseModName = (fileName: string): string => fileName.replace(/\.disabled$/i, "");

export function mergeClientMods(current: string[], add: string[]): string[] {
  const seen = new Set(current);
  const out = [...current];
  for (const raw of add) {
    const name = baseModName(raw);
    if (!name || seen.has(name)) continue;
    seen.add(name);
    out.push(name);
  }
  return out;
}

export function dropClientMods(current: string[], remove: string[]): string[] {
  const gone = new Set(remove.map(baseModName));
  return current.filter((n) => !gone.has(n));
}

async function filePath(serverDir: string): Promise<string> {
  return await join(serverDir, CLIENT_MODS_FILE);
}

export async function readClientMods(serverDir: string): Promise<string[]> {
  try {
    const path = await filePath(serverDir);
    if (!(await exists(path))) return [];
    const parsed = JSON.parse(await readTextFile(path)) as Partial<ClientModsFile>;
    return Array.isArray(parsed?.mods) ? parsed.mods.filter((n): n is string => typeof n === "string") : [];
  } catch {
    return [];
  }
}

async function writeClientMods(serverDir: string, mods: string[]): Promise<void> {
  const path = await filePath(serverDir);
  if (mods.length === 0) {
    await remove(path).catch(() => {});
    return;
  }
  const payload: ClientModsFile = { version: 1, mods };
  await writeTextFile(path, JSON.stringify(payload, null, 2));
}

/** Registra mods como "só de cliente" (chame depois de desativá-los no servidor). */
export async function addClientMods(serverDir: string, fileNames: string[]): Promise<void> {
  if (fileNames.length === 0) return;
  await writeClientMods(serverDir, mergeClientMods(await readClientMods(serverDir), fileNames));
}

/** Tira da lista (o mod voltou a ficar ativo no servidor, ou foi apagado). */
export async function removeClientMods(serverDir: string, fileNames: string[]): Promise<void> {
  if (fileNames.length === 0) return;
  const current = await readClientMods(serverDir);
  const next = dropClientMods(current, fileNames);
  if (next.length !== current.length) await writeClientMods(serverDir, next);
}
