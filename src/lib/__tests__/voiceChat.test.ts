import { describe, it, expect, beforeEach, vi } from "vitest";
import { hasVoiceMod, hasVoiceModFile, isVoiceModId, isVoiceNoteDismissed, dismissVoiceNote } from "@/lib/voiceChat";
import type { ModIdentity } from "@/lib/modIdentity";

const mod = (file_name: string, mod_id: string | null, enabled = true): ModIdentity => ({ file_name, enabled, mod_id, version: "1", loader: "fabric" });

describe("mod de chat de voz", () => {
  it("reconhece pelo id declarado, sem diferenciar maiúsculas", () => {
    expect(isVoiceModId("voicechat")).toBe(true);
    expect(isVoiceModId("PlasmoVoice")).toBe(true);
    expect(isVoiceModId("voicechat-addon")).toBe(false);
    expect(isVoiceModId(null)).toBe(false);
  });

  it("só conta se estiver ativo no servidor", () => {
    expect(hasVoiceMod([mod("a.jar", "lithium"), mod("v.jar", "voicechat")])).toBe(true);
    expect(hasVoiceMod([mod("v.jar.disabled", "voicechat", false)])).toBe(false);
    expect(hasVoiceMod([mod("x.jar", null)])).toBe(false);
  });

  it("pelo nome do arquivo (visão do convidado), sem falso positivo em nomes parecidos", () => {
    expect(hasVoiceModFile(["voicechat-fabric-1.21.1-2.5.26.jar"])).toBe(true);
    expect(hasVoiceModFile(["PlasmoVoice-fabric-2.1.0.jar"])).toBe(true);
    expect(hasVoiceModFile(["simple-voice-chat-forge-1.20.1.jar"])).toBe(true);
    expect(hasVoiceModFile(["lithium.jar", "sodium-fabric.jar", "voice-recognition-lib.jar", "invoicechat.jar"])).toBe(false);
  });
});

// O ambiente de teste é Node (sem localStorage): um armazenamento em memória faz o papel dele.
function stubLocalStorage() {
  const data = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => void data.set(k, v),
    removeItem: (k: string) => void data.delete(k),
    clear: () => data.clear(),
  });
}

describe("aviso dispensado", () => {
  beforeEach(() => stubLocalStorage());

  it("lembra por servidor", () => {
    expect(isVoiceNoteDismissed("Meu Servidor")).toBe(false);
    dismissVoiceNote("Meu Servidor");
    expect(isVoiceNoteDismissed("Meu Servidor")).toBe(true);
    expect(isVoiceNoteDismissed("Outro")).toBe(false);
  });

  it("ignora um valor corrompido no armazenamento", () => {
    localStorage.setItem("cubicase.voiceNoteDismissed", "{ruim");
    expect(isVoiceNoteDismissed("x")).toBe(false);
  });
});
