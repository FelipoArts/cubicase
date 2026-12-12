import { invoke } from "@tauri-apps/api/core";
import { readModIdentities, type ModIdentity } from "@/lib/modIdentity";
import { addClientMods } from "@/lib/clientMods";
import type { ClientOnlyHints } from "@/lib/crashAnalyzer";
import { modsToKeep } from "@/lib/modDeps";

// ============================================================
// Desativar de uma vez os mods só de cliente de um servidor
// ============================================================
// Usado depois de um crash cujo log aponta mods só de cliente: o que o log nomeia (id ou arquivo) e o que os próprios
// jars declaram (ou a lista de mods conhecidos) viram `.jar.disabled` e ficam registrados como "só de cliente", então
// o convidado continua recebendo todos eles em "Preparar e jogar".
// ============================================================

/**
 * Quais mods ATIVOS desativar: os que o log do crash nomeou + os marcados como só de cliente. Os marcados (que só
 * "parecem" de cliente) NÃO saem se um mod que continua ativo os exige (ex.: uma biblioteca de configuração): tirar um
 * jar de que outro mod depende derruba o servidor com "requires ..., which is missing". Os que o crash nomeou saem
 * sempre: foi o próprio log que os acusou.
 */
export function pickClientOnlyTargets(identities: ModIdentity[], hints?: ClientOnlyHints): ModIdentity[] {
  const ids = new Set((hints?.modIds ?? []).map((i) => i.toLowerCase()));
  const files = new Set((hints?.files ?? []).map((f) => f.toLowerCase()));
  const named = identities.filter(
    (i) => i.enabled && ((i.mod_id !== null && ids.has(i.mod_id.toLowerCase())) || files.has(i.file_name.toLowerCase())),
  );
  const namedFiles = new Set(named.map((i) => i.file_name));
  const flagged = identities.filter((i) => i.enabled && i.client_only && !namedFiles.has(i.file_name));
  const keep = new Set(modsToKeep(identities, flagged, named).map((k) => k.mod.file_name));
  return [...named, ...flagged.filter((i) => !keep.has(i.file_name))];
}

/** Desativa esses mods no servidor e os registra como só de cliente. Devolve os nomes dos arquivos desativados. */
export async function disableClientOnlyMods(serverDir: string, hints?: ClientOnlyHints): Promise<string[]> {
  const identities = await readModIdentities(serverDir, "mods");
  const targets = pickClientOnlyTargets(identities, hints);
  const disabled: string[] = [];
  for (const target of targets) {
    await invoke("toggle_mod", { serverDir, fileName: target.file_name, folderName: "mods" });
    disabled.push(target.file_name);
  }
  await addClientMods(serverDir, disabled);
  return disabled;
}
