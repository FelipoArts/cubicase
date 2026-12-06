import { describe, it, expect } from "vitest";
import { applyKnownServerInfoPatch, useAppStore, type KnownServer } from "../store";

const base = (over: Partial<KnownServer> = {}): KnownServer => ({
  shortCode: "ABC123", name: "Mundo", version: "1.20.1", serverType: "forge", description: "", status: "online", minecraftStatus: "online",
  port: 25565, connectName: null, maxPlayers: 20, currentPlayers: 0, lastSeenOnline: null, lastConfirmedAt: null, onlineSince: null,
  addedAt: "2026-01-01T00:00:00Z", isOwnServer: false, networkProvider: "link-v1", forgeVersion: "47.2.0", modLoaderVersion: null, ...over,
});

describe("atualizar o endereço e os dados que o host mudou", () => {
  it("troca o endereço personalizado de quem adicionou o servidor antes de o host personalizar", () => {
    const before = base({ connectName: null });
    const after = applyKnownServerInfoPatch(before, { connectName: "kukusen" });
    expect(after.connectName).toBe("kukusen");
    expect(before.connectName).toBeNull(); // não altera o objeto antigo
  });

  it("volta para null quando o host remove a personalização", () => {
    expect(applyKnownServerInfoPatch(base({ connectName: "kukusen" }), { connectName: null }).connectName).toBeNull();
  });

  it("não regrava nem cria objeto novo quando nada mudou (evita re-renderizar a lista a cada consulta)", () => {
    const s = base({ connectName: "kukusen" });
    expect(applyKnownServerInfoPatch(s, { connectName: "kukusen", name: "Mundo" })).toBe(s);
  });

  it("campos ausentes (undefined) são ignorados em vez de apagar o que já havia", () => {
    const s = base({ connectName: "kukusen", version: "1.20.1" });
    const next = applyKnownServerInfoPatch(s, { connectName: undefined, version: "1.21.1" });
    expect(next.connectName).toBe("kukusen");
    expect(next.version).toBe("1.21.1");
  });

  it("a ação da store só mexe no servidor certo", () => {
    useAppStore.setState({ knownServers: [base(), base({ shortCode: "ZZZ999", connectName: "outro" })] });
    useAppStore.getState().updateKnownServerInfo("ABC123", { connectName: "kukusen" });
    const [a, b] = useAppStore.getState().knownServers;
    expect([a.connectName, b.connectName]).toEqual(["kukusen", "outro"]);
    const ref = useAppStore.getState().knownServers;
    useAppStore.getState().updateKnownServerInfo("ABC123", { connectName: "kukusen" }); // igual: não muda a lista
    expect(useAppStore.getState().knownServers).toBe(ref);
  });
});
