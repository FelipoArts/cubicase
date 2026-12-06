import { invoke } from "@tauri-apps/api/core";
import { join } from "@tauri-apps/api/path";
import { exists, readTextFile, writeTextFile } from "@tauri-apps/plugin-fs";
import { t as tn } from "@/i18n";
import type { ModrinthVersion } from "@/lib/modrinth";
import { isModrinthCdnUrl, primaryPackFile } from "@/lib/worldPacks";

// ============================================================
// Conteúdo do convidado: texturas e shaders que o host quer que o convidado receba
// ============================================================
// O host guarda os arquivos em `<servidor>/guest-content/resourcepacks|shaderpacks/` (o servidor nunca os carrega) e,
// em "Preparar e jogar", o convidado os recebe e o jogo já os usa. Este módulo é o lado do HOST: listar, adicionar
// (arquivo local ou Modrinth), remover e escolher o que já vem ativado. O lado do convidado está em
// guestContentSync.ts; a lista que o Rust serve ao convidado vem de src-tauri/src/guest_content.rs.
// ============================================================

export type GuestContentKind = "resourcepack" | "shader";

/** Pasta de cada tipo, tanto dentro de guest-content/ no servidor quanto dentro da instância do jogo. */
export const CONTENT_FOLDERS: Record<GuestContentKind, string> = { resourcepack: "resourcepacks", shader: "shaderpacks" };
export const CONTENT_KINDS: GuestContentKind[] = ["resourcepack", "shader"];

/** Uma textura ou shader da lista que o host oferece (formato de `list_local_guest_content` e de GET /content). */
export interface GuestContentEntry {
  kind: GuestContentKind;
  filename: string;
  size_bytes: number;
  sha1: string;
  /** "modrinth": o mesmo arquivo existe na Modrinth (o convidado baixa de lá). "unknown": só o host o tem. */
  source: "modrinth" | "unknown";
  /** O host quer que o convidado já entre com isto ativado. */
  default_on: boolean;
}

/** Acima disto algo está errado (mesmo teto do Rust). */
export const MAX_CONTENT_BYTES = 600 * 1024 * 1024;

const RESERVED = /[/\\:*?"<>|\u0000-\u001f]/;

/** Nome de arquivo aceitável: um componente só, `.zip`, sem caracteres reservados (mesma regra do Rust). */
export function isSafeContentFilename(name: unknown): name is string {
  if (typeof name !== "string" || name.length === 0 || name.length > 150) return false;
  if (RESERVED.test(name) || name.includes("..") || /[ .]$/.test(name)) return false;
  return /\.zip$/i.test(name);
}

export function contentKey(kind: GuestContentKind, filename: string): string {
  return `${CONTENT_FOLDERS[kind]}/${filename}`;
}

/** "Complementary_Reimagined_r5.zip" -> "Complementary Reimagined r5". */
export function contentDisplayName(filename: string): string {
  return filename.replace(/\.zip$/i, "").replace(/[_]+/g, " ").trim();
}

// ---------- metadados (nome e "já vem ativado") ----------

const META_FILE = "cubicase-guest-content.json";

interface ContentMeta {
  version: 1;
  items: Record<string, { name?: string; defaultOn?: boolean }>;
}

export async function readContentMeta(serverDir: string): Promise<ContentMeta> {
  try {
    const path = await join(serverDir, META_FILE);
    if (!(await exists(path))) return { version: 1, items: {} };
    const parsed = JSON.parse(await readTextFile(path)) as Partial<ContentMeta>;
    return { version: 1, items: parsed?.items && typeof parsed.items === "object" ? parsed.items : {} };
  } catch {
    return { version: 1, items: {} };
  }
}

async function writeContentMeta(serverDir: string, meta: ContentMeta): Promise<void> {
  await writeTextFile(await join(serverDir, META_FILE), JSON.stringify(meta, null, 2));
}

async function updateMeta(serverDir: string, change: (items: ContentMeta["items"]) => void): Promise<void> {
  const meta = await readContentMeta(serverDir);
  change(meta.items);
  await writeContentMeta(serverDir, meta);
}

/** Nomes de exibição (da Modrinth ou do arquivo) por chave `pasta/arquivo`. */
export async function readContentNames(serverDir: string): Promise<Record<string, string>> {
  const { items } = await readContentMeta(serverDir);
  const out: Record<string, string> = {};
  for (const [key, v] of Object.entries(items)) if (v?.name) out[key] = v.name;
  return out;
}

// ---------- operações do host ----------

export const listGuestContent = (serverDir: string) => invoke<GuestContentEntry[]>("list_local_guest_content", { serverDir });

/** Liga/desliga "já vem ativado" para um item. */
export async function setContentDefault(serverDir: string, kind: GuestContentKind, filename: string, on: boolean): Promise<void> {
  await updateMeta(serverDir, (items) => {
    const key = contentKey(kind, filename);
    items[key] = { ...items[key], defaultOn: on };
  });
}

export async function addContentFromFile(serverDir: string, kind: GuestContentKind, srcPath: string): Promise<string> {
  const name = await invoke<string>("add_guest_content_file", { serverDir, kind, srcPath });
  await updateMeta(serverDir, (items) => {
    const key = contentKey(kind, name);
    items[key] = { ...items[key], name: items[key]?.name ?? contentDisplayName(name) };
  });
  return name;
}

/** Baixa uma textura ou shader da Modrinth para a pasta do conteúdo do convidado. Lança com mensagem clara se não puder. */
export async function addContentFromModrinth(serverDir: string, kind: GuestContentKind, version: ModrinthVersion, title: string): Promise<string> {
  const file = primaryPackFile(version);
  if (!file) throw new Error(tn("packs.err.noFile"));
  if (!isSafeContentFilename(file.filename)) throw new Error(tn("packs.err.notZip"));
  if (!isModrinthCdnUrl(file.url)) throw new Error(tn("packs.err.noFile"));
  if (typeof file.size === "number" && file.size > MAX_CONTENT_BYTES) throw new Error(tn("packs.err.tooBig"));
  const destPath = await join(serverDir, "guest-content", CONTENT_FOLDERS[kind], file.filename);
  await invoke("download_mod_file", { url: file.url, destPath, expectedSha1: file.hashes.sha1 ?? null });
  await updateMeta(serverDir, (items) => {
    const key = contentKey(kind, file.filename);
    items[key] = { ...items[key], name: title };
  });
  return file.filename;
}

export async function removeContent(serverDir: string, kind: GuestContentKind, filename: string): Promise<void> {
  await invoke("remove_guest_content_file", { serverDir, kind, fileName: filename });
  await updateMeta(serverDir, (items) => {
    delete items[contentKey(kind, filename)];
  });
}

/** Resumo para o topo da aba: "1 textura, 1 shader". */
export function countByKind(entries: { kind: GuestContentKind }[]): Record<GuestContentKind, number> {
  const out: Record<GuestContentKind, number> = { resourcepack: 0, shader: 0 };
  for (const e of entries) out[e.kind]++;
  return out;
}
