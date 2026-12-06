import { describe, it, expect, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/path", () => ({ join: async (...p: string[]) => p.join("/") }));
vi.mock("@tauri-apps/plugin-fs", () => ({ exists: vi.fn(), readTextFile: vi.fn(), writeTextFile: vi.fn(), remove: vi.fn() }));

import { pickClientOnlyTargets } from "@/lib/clientModsActions";
import type { ModIdentity } from "@/lib/modIdentity";

const mod = (file_name: string, mod_id: string | null, over: Partial<ModIdentity> = {}): ModIdentity => ({
  file_name, enabled: true, mod_id, version: "1", loader: "forge", ...over,
});

describe("quais mods desativar depois de um crash de mod só de cliente", () => {
  const ids = [
    mod("betterf3-7.jar", "betterf3"),
    mod("oculus-1.6.jar", "oculus"),
    mod("lithium.jar", "lithium"),
    mod("sodium.jar", "sodium", { client_only: true }),
    mod("velho.jar.disabled", "velho", { enabled: false }),
  ];

  it("pega o que o log nomeou por id (sem diferenciar maiúsculas) e por nome de arquivo", () => {
    const picked = pickClientOnlyTargets(ids, { modIds: ["BetterF3"], files: ["OCULUS-1.6.jar"] }).map((m) => m.file_name);
    expect(picked).toEqual(["betterf3-7.jar", "oculus-1.6.jar", "sodium.jar"]);
  });

  it("inclui o que o próprio jar declara como só de cliente, mesmo sem pista do log", () => {
    expect(pickClientOnlyTargets(ids).map((m) => m.file_name)).toEqual(["sodium.jar"]);
  });

  it("nunca mexe em mod que o log não citou nem se declara de cliente, nem nos já desativados", () => {
    const picked = pickClientOnlyTargets(ids, { modIds: ["velho"], files: [] }).map((m) => m.file_name);
    expect(picked).not.toContain("lithium.jar");
    expect(picked).not.toContain("velho.jar.disabled");
  });
});
