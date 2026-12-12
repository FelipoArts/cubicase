import { invoke } from "@tauri-apps/api/core";
import { readModIdentities, type ModIdentity } from "@/lib/modIdentity";
import { baseModName, removeClientMods } from "@/lib/clientMods";

// ============================================================
// Dependências entre mods: nunca desativar um mod de que outro mod ativo precisa
// ============================================================
// Quem desativa mods "só de cliente" (importação de modpack, botão do crash) pode derrubar o servidor sem querer: se
// o mod desativado é uma biblioteca (ex.: Yet Another Config Lib) que um mod ATIVO exige, o loader recusa subir
// ("requires any version of X, which is missing"). O Fabric Loader sabe lidar com isso: um mod só de cliente que
// continua na pasta é ignorado no servidor mas ainda conta como presente para quem depende dele (ver ModResolver:
// dependência de mod "present but disabled for the current env" é rebaixada para sugestão). Então manter o jar ativo é
// seguro, e retirá-lo da pasta é que quebra. Aqui ficam as funções puras dessa regra e a ação de reativar.
// ============================================================

const key = (s: string): string => s.toLowerCase();

export interface KeptMod {
  mod: ModIdentity;
  /** Quem exige este mod (id ou nome do arquivo), para explicar ao usuário. */
  requiredBy: string[];
}

const label = (m: ModIdentity): string => m.mod_id ?? baseModName(m.file_name);

/**
 * Dos mods que o app pretende desativar (`candidates`), quais NÃO podem sair porque um mod que continua ativo os exige.
 * `fixed` são mods que vão sair de qualquer jeito (ex.: o crash os nomeou): não são protegidos, mas também não contam
 * como "continua ativo". Repete até estabilizar, porque proteger um mod pode exigir proteger as dependências dele.
 */
export function modsToKeep(identities: ModIdentity[], candidates: ModIdentity[], fixed: ModIdentity[] = []): KeptMod[] {
  const out = new Set(candidates.map((c) => c.file_name));
  const fixedFiles = new Set(fixed.map((f) => f.file_name));
  const kept = new Map<string, KeptMod>();
  for (let changed = true; changed; ) {
    changed = false;
    const staying = identities.filter((i) => i.enabled && !fixedFiles.has(i.file_name) && !out.has(i.file_name));
    const required = new Map<string, string[]>();
    for (const m of staying) {
      for (const dep of m.requires ?? []) required.set(key(dep), [...(required.get(key(dep)) ?? []), label(m)]);
    }
    for (const c of candidates) {
      if (!out.has(c.file_name) || !c.mod_id) continue;
      const by = required.get(key(c.mod_id));
      if (by && by.length > 0) {
        out.delete(c.file_name);
        kept.set(c.file_name, { mod: c, requiredBy: [...new Set(by)] });
        changed = true;
      }
    }
  }
  return [...kept.values()];
}

/** Mods desativados (arquivo `.disabled`) de que algum mod ativo precisa, e que nenhum jar ativo já fornece. */
export function findDisabledRequirements(identities: ModIdentity[]): KeptMod[] {
  const activeIds = new Set(identities.filter((i) => i.enabled && i.mod_id).map((i) => key(i.mod_id as string)));
  const required = new Map<string, string[]>();
  for (const m of identities.filter((i) => i.enabled)) {
    for (const dep of m.requires ?? []) required.set(key(dep), [...(required.get(key(dep)) ?? []), label(m)]);
  }
  const out: KeptMod[] = [];
  for (const m of identities.filter((i) => !i.enabled && i.mod_id)) {
    const id = key(m.mod_id as string);
    if (activeIds.has(id)) continue;
    const by = required.get(id);
    if (by && by.length > 0) out.push({ mod: m, requiredBy: [...new Set(by)] });
  }
  return out;
}

/** Reativa o que `mods` pede (arquivo `.disabled` -> `.jar`) e tira esses nomes da lista "só de cliente". */
async function enableAll(serverDir: string, mods: ModIdentity[]): Promise<string[]> {
  const enabled: string[] = [];
  for (const m of mods) {
    await invoke("toggle_mod", { serverDir, fileName: m.file_name, folderName: "mods" });
    enabled.push(baseModName(m.file_name));
  }
  if (enabled.length > 0) await removeClientMods(serverDir, enabled).catch(() => {});
  return enabled;
}

/**
 * Logo depois de importar um modpack: o que o pacote marcou como "só de cliente" já está `.disabled`; reativa os que
 * algum mod ativo exige (continuam indo ao convidado como mods normais). Devolve os nomes reativados.
 */
export async function restoreRequiredClientMods(serverDir: string, clientOnlyFiles: string[]): Promise<string[]> {
  if (clientOnlyFiles.length === 0) return [];
  const identities = await readModIdentities(serverDir, "mods");
  const wanted = new Set(clientOnlyFiles.map((f) => key(baseModName(f))));
  const disabledByPack = identities.filter((i) => !i.enabled && wanted.has(key(baseModName(i.file_name))));
  // Ativos de verdade = os que não foram desativados pelo pacote; o que o pacote desativou é "candidato".
  const asIfEnabled = identities.map((i) => (disabledByPack.includes(i) ? { ...i, enabled: true } : i));
  const keep = modsToKeep(asIfEnabled, disabledByPack.map((m) => ({ ...m, enabled: true })));
  const files = new Set(keep.map((k) => k.mod.file_name));
  return enableAll(serverDir, disabledByPack.filter((m) => files.has(m.file_name)));
}

/** Ids pedidos por um crash ("a" ou "[a, b]") em lista. */
export function splitDepIds(dep: string): string[] {
  return dep.replace(/[[\]]/g, "").split(",").map((d) => d.trim()).filter(Boolean);
}

/** Depois de um crash por dependência faltando: reativa os jars desativados que têm um dos ids pedidos. */
export async function reenableMissingDependencies(serverDir: string, depIds: string[]): Promise<string[]> {
  const wanted = new Set(depIds.flatMap(splitDepIds).map(key));
  const identities = await readModIdentities(serverDir, "mods");
  const active = new Set(identities.filter((i) => i.enabled && i.mod_id).map((i) => key(i.mod_id as string)));
  const targets = identities.filter((i) => !i.enabled && i.mod_id && wanted.has(key(i.mod_id)) && !active.has(key(i.mod_id)));
  return enableAll(serverDir, targets);
}
