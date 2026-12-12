import { describe, it, expect, vi, beforeEach } from "vitest";

const invoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invoke(...a) }));
vi.mock("@tauri-apps/api/path", () => ({ join: async (...p: string[]) => p.join("/") }));
vi.mock("@tauri-apps/plugin-fs", () => ({ exists: vi.fn(async () => false), readTextFile: vi.fn(), writeTextFile: vi.fn(), remove: vi.fn() }));

import { modsToKeep, findDisabledRequirements, splitDepIds, reenableMissingDependencies, restoreRequiredClientMods } from "@/lib/modDeps";
import { pickClientOnlyTargets } from "@/lib/clientModsActions";
import type { ModIdentity } from "@/lib/modIdentity";

const mod = (file_name: string, mod_id: string | null, over: Partial<ModIdentity> = {}): ModIdentity => ({
  file_name, enabled: true, mod_id, version: "1", loader: "fabric", requires: [], ...over,
});

// O modpack do relato: modmenu, puzzle e a YACL vêm "só de cliente"; Controlify e Zoomify exigem a YACL.
const pack = (): ModIdentity[] => [
  mod("controlify.jar", "controlify", { requires: ["yet_another_config_lib_v3", "fabric-api"] }),
  mod("zoomify.jar", "zoomify", { requires: ["yet_another_config_lib_v3"] }),
  mod("yacl.jar", "yet_another_config_lib_v3", { client_only: true }),
  mod("modmenu.jar", "modmenu", { client_only: true }),
  mod("puzzle.jar", "puzzle", { client_only: true }),
  mod("lithium.jar", "lithium"),
];

describe("mods que não podem sair porque outro mod ativo os exige", () => {
  it("mantém a YACL (Controlify e Zoomify a exigem) e deixa sair os que ninguém exige", () => {
    const flagged = pack().filter((m) => m.client_only);
    const keep = modsToKeep(pack(), flagged);
    expect(keep.map((k) => k.mod.file_name)).toEqual(["yacl.jar"]);
    expect(keep[0].requiredBy).toEqual(["controlify", "zoomify"]);
  });

  it("se quem exige também vai sair, não protege nada", () => {
    const ids = [mod("a.jar", "a", { client_only: true, requires: ["b"] }), mod("b.jar", "b", { client_only: true })];
    expect(modsToKeep(ids, ids)).toEqual([]);
  });

  it("protege em cadeia: o que o mantido exige também fica", () => {
    const ids = [mod("m.jar", "m", { requires: ["a"] }), mod("a.jar", "a", { client_only: true, requires: ["b"] }), mod("b.jar", "b", { client_only: true })];
    expect(modsToKeep(ids, [ids[1], ids[2]]).map((k) => k.mod.file_name).sort()).toEqual(["a.jar", "b.jar"]);
  });

  it("ignora maiúsculas e mods sem id", () => {
    const ids = [mod("m.jar", "m", { requires: ["YACL"] }), mod("y.jar", "yacl", { client_only: true }), mod("x.jar", null, { client_only: true })];
    expect(modsToKeep(ids, [ids[1], ids[2]]).map((k) => k.mod.file_name)).toEqual(["y.jar"]);
  });
});

describe("botão de desativar mods só de cliente", () => {
  it("não desativa a YACL que Controlify e Zoomify exigem, mas desativa modmenu e puzzle", () => {
    expect(pickClientOnlyTargets(pack()).map((m) => m.file_name)).toEqual(["modmenu.jar", "puzzle.jar"]);
  });

  it("o que o log do crash nomeou sai mesmo assim", () => {
    const picked = pickClientOnlyTargets(pack(), { modIds: ["yet_another_config_lib_v3"], files: [] }).map((m) => m.file_name);
    expect(picked).toEqual(["yacl.jar", "modmenu.jar", "puzzle.jar"]);
  });
});

describe("mod desativado que outro mod ativo exige", () => {
  it("lista só o que de fato falta", () => {
    const ids = pack().map((m) => (m.mod_id === "yet_another_config_lib_v3" ? { ...m, enabled: false, file_name: "yacl.jar.disabled" } : m));
    const found = findDisabledRequirements(ids);
    expect(found.map((f) => f.mod.file_name)).toEqual(["yacl.jar.disabled"]);
    expect(found[0].requiredBy).toEqual(["controlify", "zoomify"]);
  });

  it("não acusa quando outro jar ativo já fornece o mesmo id, nem quando ninguém o exige", () => {
    const ids = [
      mod("m.jar", "m", { requires: ["lib"] }),
      mod("lib.jar", "lib"),
      mod("lib-velha.jar.disabled", "lib", { enabled: false }),
      mod("solto.jar.disabled", "solto", { enabled: false }),
    ];
    expect(findDisabledRequirements(ids)).toEqual([]);
  });
});

describe("reativar o que falta", () => {
  beforeEach(() => invoke.mockReset());

  it("splitDepIds entende um id e uma lista de candidatos", () => {
    expect(splitDepIds("yacl")).toEqual(["yacl"]);
    expect(splitDepIds("[a, b]")).toEqual(["a", "b"]);
  });

  it("reativa o jar desativado com o id pedido e só ele", async () => {
    const ids = [
      mod("yacl.jar.disabled", "yet_another_config_lib_v3", { enabled: false }),
      mod("outro.jar.disabled", "outro", { enabled: false }),
      mod("controlify.jar", "controlify"),
    ];
    invoke.mockImplementation(async (cmd: string) => (cmd === "read_mod_identities" ? ids : undefined));
    const names = await reenableMissingDependencies("C:/srv", ["yet_another_config_lib_v3"]);
    expect(names).toEqual(["yacl.jar"]);
    const toggles = invoke.mock.calls.filter((c) => c[0] === "toggle_mod").map((c) => (c[1] as { fileName: string }).fileName);
    expect(toggles).toEqual(["yacl.jar.disabled"]);
  });

  it("não faz nada quando o mod pedido não está na pasta", async () => {
    invoke.mockImplementation(async (cmd: string) => (cmd === "read_mod_identities" ? [mod("controlify.jar", "controlify")] : undefined));
    expect(await reenableMissingDependencies("C:/srv", ["yet_another_config_lib_v3"])).toEqual([]);
    expect(invoke.mock.calls.some((c) => c[0] === "toggle_mod")).toBe(false);
  });

  it("depois de importar um modpack, reativa só a biblioteca que um mod ativo exige", async () => {
    const ids = pack().map((m) => (m.client_only ? { ...m, enabled: false, file_name: `${m.file_name}.disabled` } : m));
    invoke.mockImplementation(async (cmd: string) => (cmd === "read_mod_identities" ? ids : undefined));
    const names = await restoreRequiredClientMods("C:/srv", ["yacl.jar", "modmenu.jar", "puzzle.jar"]);
    expect(names).toEqual(["yacl.jar"]);
    const toggles = invoke.mock.calls.filter((c) => c[0] === "toggle_mod").map((c) => (c[1] as { fileName: string }).fileName);
    expect(toggles).toEqual(["yacl.jar.disabled"]);
  });
});
