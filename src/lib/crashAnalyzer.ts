// ============================================================
// Analisador de causa de crash (baseado em regras, sem IA)
// ============================================================
// Recebe o texto bruto de um crash-report do Minecraft/Forge (ou, na
// ausência de um, a cauda de logs/latest.log — ver `crashReportText` no
// evento `mc-diagnostic` emitido por src-tauri/src/lib.rs) e tenta
// reconhecer padrões conhecidos para explicar a causa no idioma da interface.
//
// Isso complementa `detect_known_mc_error` (Rust), que só olha UMA linha de
// stdout por vez — aqui temos o texto inteiro do crash, o que permite
// reconhecer padrões que só aparecem combinados (ex: nome do mod + "requires
// version" em linhas próximas).
//
// Se nenhuma regra bater, retorna `null` e o chamador cai no texto genérico
// já fornecido pelo Rust (`unknown_crash`).
//
// A regra de OOM recebe também o retrato de RAM real da máquina (ver
// resourceDiagnostics.ts) para diferenciar "aumente a RAM alocada" (o PC tem
// de sobra) de "o computador não tem RAM suficiente" (upgrade de hardware).
// ============================================================

import { explainRamAllocation, type ResourceSnapshot } from "@/lib/resourceDiagnostics";
import { t, type TKey } from "@/i18n";

/** Pistas do crash sobre quais mods são só de cliente (ids e/ou nomes de arquivo .jar), para o app poder desativá-los. */
export interface ClientOnlyHints {
  modIds: string[];
  files: string[];
}

/** Um mod que falta e quem o exige (lido da mensagem do Fabric: "Mod 'X' (x) 1.0 requires any version of Y, which is missing!"). */
export interface MissingDependency {
  /** Id pedido (ou "[a, b]" quando serve qualquer um dos dois). */
  dep: string;
  requiredBy: string[];
}

export interface CrashAnalysis {
  code: string;
  title: string;
  message: string;
  /** Só na regra de "falta um mod que outro mod exige" (Fabric/Quilt). */
  missingDeps?: MissingDependency[];
  /** Só na regra de "mod só de cliente no servidor". */
  clientOnlyHints?: ClientOnlyHints;
}

interface CrashRule {
  code: string;
  title: TKey;
  test: (text: string) => boolean;
  build: (text: string, resources: ResourceSnapshot) => string;
}

function firstMatch(text: string, pattern: RegExp): string | null {
  const m = text.match(pattern);
  return m ? m[1]?.trim() ?? null : null;
}

/** Sinais clássicos de um mod só de cliente carregado num servidor (classes gráficas do Minecraft que não existem lá). */
const CLIENT_ONLY_SIGNS =
  /for invalid dist DEDICATED_SERVER|Attempted to load class net\/minecraft\/client|(ClassNotFoundException|NoClassDefFoundError):\s*(net[./]minecraft[./]client|com[./]mojang[./]blaze3d)|Dist\.CLIENT.*dedicated server/i;

/**
 * Tira do texto do crash os mods suspeitos: "Suspected Mods: Nome (id), Outro (id2)" (relatório do Forge) e as linhas
 * "Mod File: ....jar". Sem repetir, e sem o próprio Minecraft/Forge.
 */
export function extractClientOnlyHints(text: string): ClientOnlyHints {
  const modIds = new Set<string>();
  const files = new Set<string>();
  const suspected = text.match(/Suspected Mods?:\s*([^\r\n]+)/i)?.[1] ?? "";
  for (const m of suspected.matchAll(/\(([\w.\-]+)\)/g)) modIds.add(m[1].toLowerCase());
  // O caminho do jar pode vir com "/" ou "\" (Windows): fica só o nome do arquivo.
  for (const m of text.matchAll(/Mod File:\s*[^\r\n]*?([^\\/\r\n]+\.jar)\s*$/gim)) files.add(m[1].trim());
  for (const skip of ["minecraft", "forge", "neoforge", "fml", "javafml", "mixin", "fabricloader", "fabric-loader"]) modIds.delete(skip);
  return { modIds: [...modIds], files: [...files] };
}

/**
 * Dependências que faltam, como o Fabric as descreve ("Mod 'Controlify' (controlify) 3.5.3 requires any version of
 * yet_another_config_lib_v3, which is missing!"), com a linha "HARD_DEP_NO_CANDIDATE" do resolvedor como segunda fonte.
 * Sem repetir e sem inventar: se o texto não tem nenhuma dessas linhas, devolve lista vazia.
 */
export function extractMissingDependencies(text: string): MissingDependency[] {
  const byDep = new Map<string, Map<string, string>>();
  const add = (dep: string, by: string) => {
    const d = dep.trim();
    const name = by.trim();
    if (!d || !name) return;
    const names = byDep.get(d) ?? new Map<string, string>();
    if (!names.has(name.toLowerCase())) names.set(name.toLowerCase(), name); // "Controlify" e "controlify" são o mesmo mod
    byDep.set(d, names);
  };
  for (const m of text.matchAll(/Mod '([^'\r\n]+)' \(([\w.\-]+)\)[^\r\n]*? requires [^\r\n]*? of (\[[^\]\r\n]+\]|[\w.\-]+), which is missing/gi)) {
    add(m[3], m[1] || m[2]);
  }
  // O relatório pode vir cortado antes das linhas "Mod '...' requires": o resolvedor repete a causa em "HARD_DEP ... {depends X @ ...}".
  for (const m of text.matchAll(/HARD_DEP(?:_NO_CANDIDATE)?\s+([\w.\-]+)\s+\S+\s+\{depends\s+([\w.\-]+)\s+@/g)) add(m[2], m[1]);
  return [...byDep.entries()].map(([dep, by]) => ({ dep, requiredBy: [...by.values()] }));
}

const RULES: CrashRule[] = [
  {
    code: "client_only_mod",
    title: "crash.clientMod.title",
    test: (t) => CLIENT_ONLY_SIGNS.test(t),
    build: (text) => {
      const { modIds, files } = extractClientOnlyHints(text);
      const names = [...(files.length ? files : modIds)].slice(0, 6).join(", ");
      return names ? t("crash.clientMod.withNames", { names }) : t("crash.clientMod.noNames");
    },
  },
  {
    code: "watchdog_hang",
    title: "crash.watchdog.title",
    test: (t) => /A single server tick took|Server thread dumped|did not respond to the shutdown/i.test(t),
    build: () => t("crash.watchdog.message"),
  },
  {
    code: "duplicate_mod_id",
    title: "crash.duplicateMod.title",
    test: (t) => /Duplicate mod id|Multiple entries with same key/i.test(t),
    build: (text) => {
      const modId = firstMatch(text, /Duplicate mod id ["'“]?([\w.\-]+)["'”]?/i);
      return modId ? t("crash.duplicateMod.withId", { modId }) : t("crash.duplicateMod.noId");
    },
  },
  {
    code: "missing_mod_dependency",
    title: "crash.missingDep.title",
    test: (t) => /Missing or unsupported mandatory dependencies|requires \[?[\w.\- ]+\]? .*but (it|that) (was not found|is missing)|requires [^\r\n]*? of [^\r\n]*?, which is missing|HARD_DEP_NO_CANDIDATE/i.test(t),
    build: (text) => {
      const missing = extractMissingDependencies(text);
      if (missing.length > 0) {
        const list = missing
          .slice(0, 6)
          .map((m) => t("crash.missingDep.item", { dep: m.dep, by: m.requiredBy.slice(0, 4).join(", ") }))
          .join("; ");
        return t("crash.missingDep.fabric", { list });
      }
      const dep = firstMatch(text, /mod ["'“]?([\w.\- ]+)["'”]? requires/i) ?? firstMatch(text, /requires \[?([\w.\- ]+)\]?/i);
      return dep ? t("crash.missingDep.withName", { dep }) : t("crash.missingDep.noName");
    },
  },
  {
    code: "mixin_conflict",
    title: "crash.mixin.title",
    test: (t) => /mixin apply failed|MixinApplicatorStandard|mixin transformation.*failed/i.test(t),
    build: () => t("crash.mixin.message"),
  },
  {
    code: "corrupted_world",
    title: "crash.corruptedWorld.title",
    test: (t) => /RegionFileException|ChunkPos.*IOException|Failed to save chunk|corrupt(ed)? (region|chunk)/i.test(t),
    build: () => t("crash.corruptedWorld.message"),
  },
  {
    code: "version_mismatch",
    title: "crash.versionMismatch.title",
    test: (t) => /(NoSuchMethodError|NoClassDefFoundError)[\s\S]{0,300}(net\.minecraft|net\.minecraftforge|net\.neoforged)/i.test(t),
    build: () => t("crash.versionMismatch.message"),
  },
  {
    code: "out_of_memory_report",
    title: "crash.oom.title",
    test: (t) => /OutOfMemoryError|Could not reserve enough space/i.test(t),
    build: (_t, resources) => explainRamAllocation(resources),
  },
];

/**
 * Analisa o texto de um crash-report (ou cauda de latest.log) e retorna a
 * causa mais provável, ou `null` se nenhuma regra reconhecida bater.
 * `resources` (opcional) é o retrato de RAM/CPU da máquina no momento do
 * crash — hoje só a regra de OOM usa, para uma recomendação mais precisa.
 */
export function analyzeCrashText(text: string | null | undefined, resources: ResourceSnapshot = {}): CrashAnalysis | null {
  if (!text) return null;
  for (const rule of RULES) {
    if (rule.test(text)) {
      const analysis: CrashAnalysis = { code: rule.code, title: t(rule.title), message: rule.build(text, resources) };
      if (rule.code === "client_only_mod") analysis.clientOnlyHints = extractClientOnlyHints(text);
      if (rule.code === "missing_mod_dependency") {
        const missing = extractMissingDependencies(text);
        if (missing.length > 0) analysis.missingDeps = missing;
      }
      return analysis;
    }
  }
  return null;
}
