import { describe, expect, it } from "vitest";
import { analyzeCrashText, extractClientOnlyHints, extractMissingDependencies } from "@/lib/crashAnalyzer";

describe("analyzeCrashText", () => {
  it("retorna null quando não há texto", () => {
    expect(analyzeCrashText(null)).toBeNull();
    expect(analyzeCrashText(undefined)).toBeNull();
    expect(analyzeCrashText("")).toBeNull();
  });

  it("retorna null quando nenhuma regra reconhece o texto", () => {
    expect(analyzeCrashText("[Server thread/INFO]: Done (12.3s)! For help, type \"help\"")).toBeNull();
  });

  it("detecta watchdog hang", () => {
    const result = analyzeCrashText("A single server tick took 60.00 seconds");
    expect(result?.code).toBe("watchdog_hang");
  });

  it("detecta mod id duplicado e extrai o nome do mod", () => {
    const result = analyzeCrashText('Duplicate mod id "examplemod" found');
    expect(result?.code).toBe("duplicate_mod_id");
    expect(result?.message).toContain("examplemod");
  });

  it("detecta mod id duplicado mesmo sem conseguir extrair o nome", () => {
    const result = analyzeCrashText("Multiple entries with same key: foo=1 and foo=2");
    expect(result?.code).toBe("duplicate_mod_id");
    expect(result?.message.length).toBeGreaterThan(0);
  });

  it("detecta dependência de mod faltando", () => {
    const result = analyzeCrashText("Missing or unsupported mandatory dependencies");
    expect(result?.code).toBe("missing_mod_dependency");
  });

  it("detecta conflito de mixin", () => {
    const result = analyzeCrashText("Mixin apply failed onLoadShared");
    expect(result?.code).toBe("mixin_conflict");
  });

  it("detecta mundo corrompido", () => {
    const result = analyzeCrashText("RegionFileException: corrupted region file");
    expect(result?.code).toBe("corrupted_world");
  });

  it("detecta incompatibilidade de versão", () => {
    const result = analyzeCrashText(
      "java.lang.NoSuchMethodError: something.method()\n\tat net.minecraft.server.MinecraftServer.run"
    );
    expect(result?.code).toBe("version_mismatch");
  });

  it("detecta OOM e delega a mensagem pro explicador de RAM", () => {
    const result = analyzeCrashText("java.lang.OutOfMemoryError: Java heap space", {
      totalRamMb: 16000,
      allocatedRamMb: 4096,
    });
    expect(result?.code).toBe("out_of_memory_report");
    expect(result?.message).toContain("RAM de sobra");
  });

  it("a primeira regra que bate vence quando o texto casa com mais de uma", () => {
    // watchdog_hang vem antes de out_of_memory_report na lista de regras.
    const text = "A single server tick took 60 seconds\njava.lang.OutOfMemoryError";
    const result = analyzeCrashText(text);
    expect(result?.code).toBe("watchdog_hang");
  });
});

describe("analyzeCrashText: mod só de cliente carregado no servidor", () => {
  const forgeCrash = [
    "java.lang.RuntimeException: Attempted to load class net/minecraft/client/gui/screens/Screen for invalid dist DEDICATED_SERVER",
    "\tat net.minecraftforge.fml.loading.RuntimeDistCleaner.processClassWithFlags(RuntimeDistCleaner.java:56)",
    "-- Mod loading issue --",
    "Details:",
    "\tMod File: C:\\Users\\x\\Cubicase\\servidores\\Mundo\\mods\\betterf3-7.0.2-forge-1.20.1.jar",
    "\tMod File: /home/x/mods/oculus-mc1.20.1-1.6.9.jar",
    "Suspected Mods: BetterF3 (betterf3), Oculus (oculus), Minecraft (minecraft)",
  ].join("\n");

  it("reconhece o sinal clássico e nomeia os mods pelos arquivos", () => {
    const result = analyzeCrashText(forgeCrash);
    expect(result?.code).toBe("client_only_mod");
    expect(result?.message).toContain("betterf3-7.0.2-forge-1.20.1.jar");
    expect(result?.message).toContain("oculus-mc1.20.1-1.6.9.jar");
    expect(result?.clientOnlyHints?.files).toEqual(["betterf3-7.0.2-forge-1.20.1.jar", "oculus-mc1.20.1-1.6.9.jar"]);
  });

  it("separa os ids suspeitos e ignora o próprio Minecraft", () => {
    expect(extractClientOnlyHints(forgeCrash).modIds).toEqual(["betterf3", "oculus"]);
  });

  it("cai na mensagem genérica quando o texto não nomeia nenhum mod", () => {
    const result = analyzeCrashText("Caused by: java.lang.NoClassDefFoundError: net/minecraft/client/Minecraft");
    expect(result?.code).toBe("client_only_mod");
    expect(result?.clientOnlyHints).toEqual({ modIds: [], files: [] });
    expect(result?.message).toContain("Mod File");
  });

  it("vence a regra de incompatibilidade de versão, que também casaria com NoClassDefFoundError", () => {
    const result = analyzeCrashText("java.lang.NoClassDefFoundError: net/minecraft/client/renderer/RenderType\n\tat net.minecraft.server.MinecraftServer.run");
    expect(result?.code).toBe("client_only_mod");
  });

  it("não confunde com um NoClassDefFoundError comum do servidor", () => {
    expect(analyzeCrashText("java.lang.NoClassDefFoundError: com/exemplo/Biblioteca\n\tat net.minecraft.server.MinecraftServer.run")?.code).toBe("version_mismatch");
  });
});

// Relatório real do Fabric (Controlify e Zoomify exigem a Yet Another Config Lib, que estava desativada).
const FABRIC_MISSING_DEP = `[15:13:54] [main/WARN]: Mod resolution failed
[15:13:54] [main/INFO]: Immediate reason: [HARD_DEP_NO_CANDIDATE controlify 3.5.3+mc26.2 {depends yet_another_config_lib_v3 @ [*]}, ROOT_FORCELOAD_SINGLE controlify 3.5.3+mc26.2]
[15:13:54] [main/INFO]: Reason: [HARD_DEP controlify 3.5.3+mc26.2 {depends yet_another_config_lib_v3 @ [*]}, HARD_DEP zoomify 2.17.0+mc26.2 {depends yet_another_config_lib_v3 @ [*]}]
[15:13:54] [main/INFO]: Fix: add [add:yet_another_config_lib_v3 1 ([(-∞,∞)])], remove [], replace []
[15:13:54] [main/ERROR]: Incompatible mods found!
net.fabricmc.loader.impl.FormattedException: Some of your mods are incompatible with the game or each other!
A potential solution has been determined, this may resolve your problem:
	 - Install yet_another_config_lib_v3, any version.
More details:
	 - Mod 'Controlify' (controlify) 3.5.3+mc26.2 requires any version of yet_another_config_lib_v3, which is missing!
	 - Mod 'Zoomify' (zoomify) 2.17.0+mc26.2 requires any version of yet_another_config_lib_v3, which is missing!`;

describe("dependência que falta (Fabric)", () => {
  it("explica quais mods faltam e quem os exige, em vez de cair no texto genérico", () => {
    const result = analyzeCrashText(FABRIC_MISSING_DEP);
    expect(result?.code).toBe("missing_mod_dependency");
    expect(result?.missingDeps).toEqual([{ dep: "yet_another_config_lib_v3", requiredBy: ["Controlify", "Zoomify"] }]);
    expect(result?.message).toContain("yet_another_config_lib_v3");
    expect(result?.message).toContain("Controlify");
    expect(result?.message).toContain("Zoomify");
  });

  it("ainda acha os dois mods quando o relatório vem cortado antes das linhas \"Mod ... requires\"", () => {
    const cut = FABRIC_MISSING_DEP.slice(0, FABRIC_MISSING_DEP.indexOf("net.fabricmc"));
    expect(extractMissingDependencies(cut)).toEqual([{ dep: "yet_another_config_lib_v3", requiredBy: ["controlify", "zoomify"] }]);
  });

  it("aceita versão pedida e vários candidatos, e não inventa nada num texto sem o padrão", () => {
    const text = "- Mod 'Alfa' (alfa) 1.0 requires version 2.0 or later of geckolib, which is missing!\n- Mod 'Beta' (beta) 1 requires any version of [a, b], which is missing!";
    expect(extractMissingDependencies(text)).toEqual([
      { dep: "geckolib", requiredBy: ["Alfa"] },
      { dep: "[a, b]", requiredBy: ["Beta"] },
    ]);
    expect(extractMissingDependencies("[Server thread/INFO]: Done (3s)!")).toEqual([]);
  });

  it("não confunde com mod só de cliente nem com outras regras", () => {
    expect(analyzeCrashText(FABRIC_MISSING_DEP)?.clientOnlyHints).toBeUndefined();
  });
});
