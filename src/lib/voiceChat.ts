import type { ModIdentity } from "@/lib/modIdentity";

// ============================================================
// Mods de chat de voz (Simple Voice Chat, Plasmo Voice)
// ============================================================
// Esses mods falam por UDP, e a conexão direta do Cubicase só leva TCP (o jogo, a lista de mods e os arquivos). O
// jogo entra normal, mas a voz não funciona. O plano B (Radmin VPN) é uma rede local, onde o UDP passa. Aqui só
// reconhecemos o mod, para o app avisar na hora certa; nada muda na conexão.
// ============================================================

/** Ids declarados dentro dos jars (fabric.mod.json, mods.toml, plugin.yml), sem diferenciar maiúsculas. */
const VOICE_MOD_IDS = ["voicechat", "plasmovoice"];

/** Sem identidade (convidado só vê nomes de arquivo): "voicechat-fabric-1.21-2.5.jar", "PlasmoVoice-fabric-2.1.jar". */
const VOICE_FILE = /(^|[^a-z])(simple[-_ ]?)?voice[-_ ]?chat([^a-z]|$)|plasmo[-_ ]?voice/i;

export function isVoiceModId(modId: string | null | undefined): boolean {
  return !!modId && VOICE_MOD_IDS.includes(modId.toLowerCase());
}

/** O servidor tem um mod de voz ATIVO? (um desativado não fala nada). */
export function hasVoiceMod(identities: ModIdentity[]): boolean {
  return identities.some((i) => i.enabled && isVoiceModId(i.mod_id));
}

/** A lista de arquivos de mods que o host oferece tem um mod de voz? */
export function hasVoiceModFile(fileNames: string[]): boolean {
  return fileNames.some((f) => VOICE_FILE.test(f));
}

const DISMISSED_KEY = "cubicase.voiceNoteDismissed";

function readDismissed(): string[] {
  try {
    const raw = typeof localStorage === "undefined" ? null : localStorage.getItem(DISMISSED_KEY);
    const parsed = raw ? (JSON.parse(raw) as unknown) : [];
    return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}

/** O host já dispensou o aviso de voz deste servidor? */
export function isVoiceNoteDismissed(serverName: string): boolean {
  return readDismissed().includes(serverName);
}

export function dismissVoiceNote(serverName: string): void {
  try {
    const all = readDismissed();
    if (!all.includes(serverName)) localStorage.setItem(DISMISSED_KEY, JSON.stringify([...all, serverName]));
  } catch {
    // Sem armazenamento: o aviso só volta a aparecer, sem prejuízo.
  }
}
