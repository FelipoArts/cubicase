import { invoke } from "@tauri-apps/api/core";
import { fetch } from "@tauri-apps/plugin-http";
import { exists, readTextFile, writeTextFile, mkdir } from "@tauri-apps/plugin-fs";
import { join } from "@tauri-apps/api/path";
import { lookupModrinthByHashes } from "@/lib/modrinth";
import { currentModsSource, modsBase } from "@/lib/modSync";
import {
  CONTENT_FOLDERS,
  CONTENT_KINDS,
  MAX_CONTENT_BYTES,
  contentKey,
  isSafeContentFilename,
  type GuestContentKind,
} from "@/lib/guestContent";

// ============================================================
// Conteúdo do convidado — lado do CONVIDADO ("Preparar e jogar")
// ============================================================
// Busca o que o host oferece (texturas e shaders), mostra ao convidado para ele escolher, baixa só o que falta e,
// por fim, ATIVA o que ele escolheu: a textura na lista do jogo (options.txt) e o shader na configuração do Iris/Oculus.
// Nada daqui trava a entrada: se algo falhar, o convidado joga mesmo assim, só sem aquele item.
// ============================================================

export interface RemoteContentEntry {
  kind: GuestContentKind;
  filename: string;
  size_bytes: number;
  sha1: string;
  source: "modrinth" | "unknown";
  default_on: boolean;
}

/** Descarta o que vier malformado ou perigoso (a lista vem de outra pessoa, o host). */
export function sanitizeRemoteContent(raw: unknown): RemoteContentEntry[] {
  if (!Array.isArray(raw)) return [];
  const out: RemoteContentEntry[] = [];
  for (const m of raw as Record<string, unknown>[]) {
    const ok =
      m &&
      CONTENT_KINDS.includes(m.kind as GuestContentKind) &&
      isSafeContentFilename(m.filename) &&
      typeof m.sha1 === "string" && /^[0-9a-f]{40}$/i.test(m.sha1) &&
      typeof m.size_bytes === "number" && Number.isFinite(m.size_bytes) && m.size_bytes >= 0 && m.size_bytes <= MAX_CONTENT_BYTES;
    if (!ok) {
      console.warn("[guestContent] entrada rejeitada:", m?.filename);
      continue;
    }
    out.push({
      kind: m.kind as GuestContentKind,
      filename: m.filename as string,
      size_bytes: m.size_bytes as number,
      sha1: (m.sha1 as string).toLowerCase(),
      source: m.source === "modrinth" ? "modrinth" : "unknown",
      default_on: m.default_on !== false,
    });
  }
  return out;
}

/**
 * Texturas e shaders que o host oferece, pelo P2P ou pelo Radmin. Um host mais antigo não tem a rota (404): lista
 * vazia, e o resto de "Preparar e jogar" segue normal. Nunca lança: conteúdo é opcional.
 */
export async function fetchRemoteContentList(shortCode: string): Promise<RemoteContentEntry[]> {
  try {
    const source = currentModsSource();
    if (source.kind === "radmin") {
      const body = await invoke<string>("fetch_radmin_content_list", { host: source.host, code: shortCode });
      return sanitizeRemoteContent(JSON.parse(body));
    }
    const res = await fetch(`${modsBase()}/content?code=${encodeURIComponent(shortCode)}`);
    if (!res.ok) return [];
    return sanitizeRemoteContent(await res.json().catch(() => []));
  } catch {
    return [];
  }
}

/** O mesmo, direto do disco: o próprio host jogando no seu servidor. */
export async function fetchLocalContentList(serverDir: string): Promise<RemoteContentEntry[]> {
  try {
    return sanitizeRemoteContent(await invoke<RemoteContentEntry[]>("list_local_guest_content", { serverDir }));
  } catch {
    return [];
  }
}

export type ContentSyncStatus = "pending" | "downloading" | "ok" | "failed";

/** Um item mostrado ao convidado em "Preparar e jogar". */
export interface ContentSyncEntry {
  kind: GuestContentKind;
  filename: string;
  sizeBytes: number;
  sha1: string;
  /** De onde vem: Modrinth, o host pela rede ("mesh") ou a pasta do próprio host ("local"). */
  source: "modrinth" | "mesh" | "local";
  /** O convidado quer receber e usar isto. Começa pelo que o host marcou como "já ativado". */
  selected: boolean;
  /** Já está na instância do convidado, com o mesmo conteúdo. */
  installed: boolean;
  status: ContentSyncStatus;
  error?: string;
}

/** Monta a lista mostrada ao convidado: o que já está instalado (mesmo hash) e o que precisa baixar. */
export async function planGuestContent(remote: RemoteContentEntry[], instanceDir: string, local: boolean): Promise<ContentSyncEntry[]> {
  const entries: ContentSyncEntry[] = [];
  for (const r of remote) {
    let installed = false;
    try {
      const path = await join(instanceDir, CONTENT_FOLDERS[r.kind], r.filename);
      if (await exists(path)) installed = (await invoke<string>("compute_file_sha1", { path })).toLowerCase() === r.sha1;
    } catch {
      installed = false;
    }
    entries.push({
      kind: r.kind,
      filename: r.filename,
      sizeBytes: r.size_bytes,
      sha1: r.sha1,
      source: local ? "local" : r.source === "modrinth" ? "modrinth" : "mesh",
      selected: r.default_on,
      installed,
      status: "pending",
    });
  }
  return entries;
}

/** Bytes que ainda vão ser baixados (só o que o convidado quer e ainda não tem). */
export function contentBytesToDownload(entries: ContentSyncEntry[]): number {
  return entries.filter((e) => e.selected && !e.installed).reduce((sum, e) => sum + e.sizeBytes, 0);
}

export interface RunContentSyncOptions {
  shortCode: string;
  instanceDir: string;
  /** Pasta do servidor do próprio host (cópia direta, sem rede). */
  serverDir?: string;
  entries: ContentSyncEntry[];
  onProgress: (entries: ContentSyncEntry[]) => void;
}

/** Baixa (ou copia) o que o convidado escolheu e ainda não tem. Nunca lança: falhas ficam em `entry.error`. */
export async function runGuestContentSync(opts: RunContentSyncOptions): Promise<void> {
  const { shortCode, instanceDir, serverDir, entries, onProgress } = opts;
  const todo = entries.filter((e) => e.selected && !e.installed);
  if (todo.length === 0) return;

  // O link vem da própria Modrinth, pelo hash (o do host nunca é usado); o que ela não tiver vem do host.
  const verified = serverDir ? new Map() : await lookupModrinthByHashes(todo.filter((e) => e.source === "modrinth").map((e) => e.sha1));

  for (const entry of todo) {
    entry.status = "downloading";
    onProgress([...entries]);
    try {
      const destPath = await join(instanceDir, CONTENT_FOLDERS[entry.kind], entry.filename);
      if (serverDir) {
        const fromPath = await join(serverDir, "guest-content", CONTENT_FOLDERS[entry.kind], entry.filename);
        await invoke("copy_local_mod_file", { fromPath, toPath: destPath });
      } else {
        const hit = entry.source === "modrinth" ? verified.get(entry.sha1) : undefined;
        const url =
          hit?.url ??
          `${modsBase()}/content/file?code=${encodeURIComponent(shortCode)}&kind=${entry.kind}&name=${encodeURIComponent(entry.filename)}`;
        await invoke("download_mod_file", { url, destPath, expectedSha1: entry.sha1 });
      }
      entry.status = "ok";
      entry.installed = true;
    } catch (err) {
      entry.status = "failed";
      entry.error = String(err);
    }
    onProgress([...entries]);
  }
}

// ============================================================
// Ativação: a textura entra na lista do jogo e o shader na configuração do Iris/Oculus
// ============================================================

/** Quebra de linha que o arquivo já usa (o Minecraft grava com a do sistema). */
const eolOf = (text: string) => (text.includes("\r\n") ? "\r\n" : "\n");

/**
 * Coloca `file/<nome>` na lista `resourcePacks` do options.txt, sem tirar nada que o jogador já tinha. O último da
 * lista é o de maior prioridade. Sem a linha (ou sem o arquivo), cria só ela: o Minecraft completa o resto.
 */
export function patchOptionsResourcePacks(text: string | null, files: string[]): string {
  const wanted = files.map((f) => `file/${f}`);
  const base = text ?? "";
  const eol = eolOf(base);
  const lines = base.length > 0 ? base.split(/\r?\n/) : [];
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  const index = lines.findIndex((l) => l.startsWith("resourcePacks:"));
  let packs: string[] = ["vanilla"];
  if (index >= 0) {
    try {
      const parsed: unknown = JSON.parse(lines[index].slice("resourcePacks:".length));
      if (Array.isArray(parsed)) packs = parsed.filter((p): p is string => typeof p === "string");
    } catch {
      // linha ilegível: recomeça só com o pacote padrão do jogo
    }
  }
  for (const w of wanted) if (!packs.includes(w)) packs.push(w);
  const line = `resourcePacks:${JSON.stringify(packs)}`;
  if (index >= 0) lines[index] = line;
  else lines.push(line);
  return lines.join(eol) + eol;
}

/** Ajusta chaves de um arquivo .properties (as outras linhas, e os comentários, ficam como estavam). */
export function patchProperties(text: string | null, values: Record<string, string>): string {
  const base = text ?? "";
  const eol = eolOf(base);
  const lines = base.length > 0 ? base.split(/\r?\n/) : [];
  if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  const pending = new Map(Object.entries(values));
  const out = lines.map((line) => {
    const m = line.match(/^\s*([^#!=\s][^=]*?)\s*=/);
    if (m && pending.has(m[1])) {
      const next = `${m[1]}=${pending.get(m[1])}`;
      pending.delete(m[1]);
      return next;
    }
    return line;
  });
  for (const [k, v] of pending) out.push(`${k}=${v}`);
  return out.join(eol) + eol;
}

/** Arquivo de configuração do mod de shaders (relativo à pasta do jogo), ou null se não conhecemos o loader. */
export function shaderConfigFile(serverType: string): string | null {
  if (serverType === "fabric" || serverType === "quilt") return "config/iris.properties";
  if (serverType === "forge" || serverType === "neoforge") return "config/oculus.properties";
  return null;
}

const APPLIED_FILE = "cubicase-applied-content.json";

interface AppliedRecord {
  version: 1;
  /** `pasta/arquivo` -> sha1 do que já foi ativado: depois da primeira vez, o convidado manda nas próprias opções. */
  applied: Record<string, string>;
}

async function readApplied(instanceDir: string): Promise<AppliedRecord> {
  try {
    const path = await join(instanceDir, APPLIED_FILE);
    if (!(await exists(path))) return { version: 1, applied: {} };
    const parsed = JSON.parse(await readTextFile(path)) as Partial<AppliedRecord>;
    return { version: 1, applied: parsed?.applied && typeof parsed.applied === "object" ? parsed.applied : {} };
  } catch {
    return { version: 1, applied: {} };
  }
}

async function readOrNull(path: string): Promise<string | null> {
  try {
    return (await exists(path)) ? await readTextFile(path) : null;
  } catch {
    return null;
  }
}

export interface ApplyContentResult {
  resourcePacks: string[];
  shader: string | null;
  /** Há shader, mas o jogo do convidado não tem um mod que o ative sozinho: ele escolhe em Opções > Shaders. */
  shaderManual: boolean;
}

/**
 * Ativa, no jogo do convidado, o que ele escolheu e ainda não tinha ativado antes. Só mexe nas chaves necessárias;
 * se o convidado desligar algo depois, nada o religa (o registro guarda o que já foi ativado).
 */
export async function applyGuestContent(instanceDir: string, serverType: string, entries: ContentSyncEntry[]): Promise<ApplyContentResult> {
  const result: ApplyContentResult = { resourcePacks: [], shader: null, shaderManual: false };
  const record = await readApplied(instanceDir);
  const fresh = entries.filter((e) => e.selected && e.installed && record.applied[contentKey(e.kind, e.filename)] !== e.sha1);
  if (fresh.length === 0) return result;

  const packs = fresh.filter((e) => e.kind === "resourcepack").map((e) => e.filename);
  if (packs.length > 0) {
    const path = await join(instanceDir, "options.txt");
    await writeTextFile(path, patchOptionsResourcePacks(await readOrNull(path), packs));
    result.resourcePacks = packs;
  }

  const shader = fresh.find((e) => e.kind === "shader");
  if (shader) {
    const rel = shaderConfigFile(serverType);
    if (rel) {
      const path = await join(instanceDir, ...rel.split("/"));
      await mkdir(await join(instanceDir, "config"), { recursive: true }).catch(() => {});
      await writeTextFile(path, patchProperties(await readOrNull(path), { shaderPack: shader.filename, enableShaders: "true" }));
      result.shader = shader.filename;
    } else {
      result.shaderManual = true;
    }
  }

  for (const e of fresh) record.applied[contentKey(e.kind, e.filename)] = e.sha1;
  await writeTextFile(await join(instanceDir, APPLIED_FILE), JSON.stringify(record, null, 2));
  return result;
}
