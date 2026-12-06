import { describe, it, expect, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/path", () => ({ join: async (...p: string[]) => p.join("/") }));
vi.mock("@tauri-apps/plugin-fs", () => ({ exists: vi.fn(), readTextFile: vi.fn(), writeTextFile: vi.fn(), mkdir: vi.fn(), remove: vi.fn(), readDir: vi.fn() }));
vi.mock("@tauri-apps/plugin-http", () => ({ fetch: vi.fn() }));

import {
  isSafeContentFilename,
  contentKey,
  contentDisplayName,
  countByKind,
} from "@/lib/guestContent";
import {
  sanitizeRemoteContent,
  patchOptionsResourcePacks,
  patchProperties,
  shaderConfigFile,
  contentBytesToDownload,
  type ContentSyncEntry,
} from "@/lib/guestContentSync";

const sha = "a".repeat(40);

describe("nome de arquivo do conteúdo", () => {
  it("aceita um .zip simples e recusa o que escaparia da pasta ou não é zip", () => {
    expect(isSafeContentFilename("Complementary_r5.1.zip")).toBe(true);
    for (const bad of ["../x.zip", "a/b.zip", "a\\b.zip", "x.jar", "", "con:.zip", "x.zip ", "x.zip.", "a".repeat(200) + ".zip"]) {
      expect(isSafeContentFilename(bad), bad).toBe(false);
    }
    expect(isSafeContentFilename(42)).toBe(false);
  });

  it("chave e nome de exibição", () => {
    expect(contentKey("shader", "x.zip")).toBe("shaderpacks/x.zip");
    expect(contentKey("resourcepack", "x.zip")).toBe("resourcepacks/x.zip");
    expect(contentDisplayName("Complementary_Reimagined_r5.zip")).toBe("Complementary Reimagined r5");
  });
});

describe("lista recebida do host", () => {
  it("fica só com o que é válido e preserva o 'já ativado' que o host escolheu", () => {
    const out = sanitizeRemoteContent([
      { kind: "shader", filename: "a.zip", size_bytes: 10, sha1: sha, source: "modrinth", default_on: false },
      { kind: "resourcepack", filename: "b.zip", size_bytes: 5, sha1: sha.toUpperCase(), source: "unknown" },
      { kind: "mod", filename: "c.zip", size_bytes: 5, sha1: sha, source: "unknown" }, // tipo desconhecido
      { kind: "shader", filename: "../d.zip", size_bytes: 5, sha1: sha, source: "unknown" }, // caminho
      { kind: "shader", filename: "e.zip", size_bytes: 5, sha1: "xyz", source: "unknown" }, // hash
      { kind: "shader", filename: "f.zip", size_bytes: 10 ** 12, sha1: sha, source: "unknown" }, // gigante
    ]);
    expect(out.map((e) => [e.kind, e.filename, e.source, e.default_on, e.sha1 === sha])).toEqual([
      ["shader", "a.zip", "modrinth", false, true],
      ["resourcepack", "b.zip", "unknown", true, true],
    ]);
    expect(sanitizeRemoteContent("lixo")).toEqual([]);
  });
});

describe("textura na lista do jogo (options.txt)", () => {
  it("acrescenta sem tirar o que o jogador já usava e sem mexer nas outras opções", () => {
    const before = 'version:3465\nfov:0.5\nresourcePacks:["vanilla","file/meu.zip"]\nlang:pt_br\n';
    const after = patchOptionsResourcePacks(before, ["faithful.zip"]);
    expect(after).toBe('version:3465\nfov:0.5\nresourcePacks:["vanilla","file/meu.zip","file/faithful.zip"]\nlang:pt_br\n');
  });

  it("não repete uma textura que já está na lista", () => {
    const before = 'resourcePacks:["vanilla","file/faithful.zip"]\n';
    expect(patchOptionsResourcePacks(before, ["faithful.zip"])).toBe(before);
  });

  it("cria a linha quando falta, e o arquivo quando não existe", () => {
    expect(patchOptionsResourcePacks("fov:0.5\n", ["a.zip"])).toBe('fov:0.5\nresourcePacks:["vanilla","file/a.zip"]\n');
    expect(patchOptionsResourcePacks(null, ["a.zip"])).toBe('resourcePacks:["vanilla","file/a.zip"]\n');
  });

  it("linha quebrada vira a lista padrão mais a textura, e a quebra de linha do arquivo é mantida", () => {
    expect(patchOptionsResourcePacks("resourcePacks:[lixo\r\nfov:1\r\n", ["a.zip"])).toBe('resourcePacks:["vanilla","file/a.zip"]\r\nfov:1\r\n');
  });
});

describe("configuração do shader (.properties)", () => {
  it("troca só as chaves pedidas e mantém comentários e as outras linhas", () => {
    const before = "# Iris\nenableShaders=false\nmaxShadowRenderDistance=32\nshaderPack=Antigo.zip\n";
    expect(patchProperties(before, { shaderPack: "Novo.zip", enableShaders: "true" })).toBe(
      "# Iris\nenableShaders=true\nmaxShadowRenderDistance=32\nshaderPack=Novo.zip\n",
    );
  });

  it("acrescenta o que falta e cria o arquivo se não existir", () => {
    expect(patchProperties("a=1\n", { shaderPack: "X.zip" })).toBe("a=1\nshaderPack=X.zip\n");
    expect(patchProperties(null, { shaderPack: "X.zip", enableShaders: "true" })).toBe("shaderPack=X.zip\nenableShaders=true\n");
  });

  it("cada loader tem o seu arquivo", () => {
    expect(shaderConfigFile("fabric")).toBe("config/iris.properties");
    expect(shaderConfigFile("forge")).toBe("config/oculus.properties");
    expect(shaderConfigFile("neoforge")).toBe("config/oculus.properties");
    expect(shaderConfigFile("paper")).toBeNull();
  });
});

describe("resumos", () => {
  const entry = (over: Partial<ContentSyncEntry>): ContentSyncEntry => ({
    kind: "shader", filename: "a.zip", sizeBytes: 100, sha1: sha, source: "modrinth", selected: true, installed: false, status: "pending", ...over,
  });

  it("só soma o que o convidado quer e ainda não tem", () => {
    expect(contentBytesToDownload([entry({}), entry({ sizeBytes: 50, installed: true }), entry({ sizeBytes: 70, selected: false })])).toBe(100);
  });

  it("conta por tipo", () => {
    expect(countByKind([{ kind: "shader" }, { kind: "resourcepack" }, { kind: "resourcepack" }])).toEqual({ resourcepack: 2, shader: 1 });
  });
});
