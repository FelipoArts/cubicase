import { describe, it, expect, vi } from "vitest";

vi.mock("@tauri-apps/api/path", () => ({ join: async (...p: string[]) => p.join("/") }));
vi.mock("@tauri-apps/plugin-fs", () => ({ exists: vi.fn(), readTextFile: vi.fn(), writeTextFile: vi.fn(), remove: vi.fn() }));

import { baseModName, mergeClientMods, dropClientMods } from "@/lib/clientMods";
import { isClientOnlyGameVersions } from "@/lib/modpackImport";
import { sanitizeRemoteMods } from "@/lib/modSync";

describe("lista de mods só de cliente", () => {
  it("guarda o nome do .jar sem o sufixo .disabled, sem repetir", () => {
    expect(baseModName("betterf3.jar.disabled")).toBe("betterf3.jar");
    expect(baseModName("betterf3.jar")).toBe("betterf3.jar");
    expect(mergeClientMods(["a.jar"], ["b.jar.disabled", "a.jar", "b.jar"])).toEqual(["a.jar", "b.jar"]);
  });

  it("tira da lista quando o mod volta a ser ativo (em qualquer das duas grafias)", () => {
    expect(dropClientMods(["a.jar", "b.jar"], ["b.jar.disabled"])).toEqual(["a.jar"]);
    expect(dropClientMods(["a.jar"], ["x.jar"])).toEqual(["a.jar"]);
  });
});

describe("etiquetas da CurseForge", () => {
  it("só 'Client' (sem 'Server') é um mod só de cliente", () => {
    expect(isClientOnlyGameVersions(["1.20.1", "Forge", "Client"])).toBe(true);
    expect(isClientOnlyGameVersions(["1.20.1", "Forge", "Client", "Server"])).toBe(false);
    expect(isClientOnlyGameVersions(["1.20.1", "Forge", "Server"])).toBe(false);
  });

  it("arquivo sem nenhuma etiqueta não é afirmado como só de cliente", () => {
    expect(isClientOnlyGameVersions(["1.20.1", "Forge"])).toBe(false);
    expect(isClientOnlyGameVersions(undefined)).toBe(false);
  });
});

describe("a lista do host chega ao convidado com a marca de só de cliente", () => {
  const sha = "a".repeat(40);
  it("preserva client_only e continua descartando entradas perigosas", () => {
    const out = sanitizeRemoteMods([
      { filename: "oculus.jar", size_bytes: 10, sha1: sha, source: "unknown", client_only: true },
      { filename: "lithium.jar", size_bytes: 10, sha1: sha, source: "modrinth" },
      { filename: "../fora.jar", size_bytes: 10, sha1: sha, source: "unknown", client_only: true },
    ]);
    expect(out.map((m) => [m.filename, m.client_only === true])).toEqual([["oculus.jar", true], ["lithium.jar", false]]);
  });

  it("um servidor antigo (sem o campo) segue funcionando", () => {
    expect(sanitizeRemoteMods([{ filename: "x.jar", size_bytes: 1, sha1: sha, source: "modrinth" }])[0].client_only).toBeUndefined();
  });
});
