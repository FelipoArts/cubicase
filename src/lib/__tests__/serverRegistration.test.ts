import { describe, it, expect, vi, beforeEach } from "vitest";

const fetchMock = vi.fn();
const invokeMock = vi.fn();
const storeCode = vi.fn();
vi.mock("@tauri-apps/plugin-http", () => ({ fetch: (...a: unknown[]) => fetchMock(...a) }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => invokeMock(...a) }));
vi.mock("@/lib/server", () => ({ updateStoredShortCode: (...a: unknown[]) => storeCode(...a) }));

import { ensureServerRegistered, isRegisteredOnCentral, RegistrationError, resetRegistrationMemory } from "@/lib/serverRegistration";
import { centralErrorMessage, isServerNotFound } from "@/lib/apiErrors";
import type { ServerInfo } from "@/lib/server";

const info = (over: Partial<ServerInfo> = {}): ServerInfo =>
  ({ name: "Mundo", path: "C:/s/Mundo", version: "1.20.1", serverType: "forge", description: "", shortCode: "ABC123", forgeVersion: "47.2.0", modLoaderVersion: null, ...over }) as ServerInfo;

const reply = (status: number) => Promise.resolve({ ok: status >= 200 && status < 300, status });

describe("registro do servidor na central", () => {
  beforeEach(() => {
    fetchMock.mockReset();
    invokeMock.mockReset();
    storeCode.mockReset();
    resetRegistrationMemory();
  });

  it("servidor que a central já conhece: não registra de novo", async () => {
    fetchMock.mockReturnValue(reply(200));
    const r = await ensureServerRegistered(info());
    expect(r).toEqual({ shortCode: "ABC123", newCode: false, justRegistered: false });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("servidor que ainda não existe na central é registrado na hora, antes de ligar", async () => {
    fetchMock.mockReturnValue(reply(404));
    invokeMock.mockResolvedValue(undefined);
    const r = await ensureServerRegistered(info());
    expect(r.justRegistered).toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("register_server_now", expect.objectContaining({ shortCode: "ABC123", name: "Mundo", serverType: "forge", forgeVersion: "47.2.0", serverDir: "C:/s/Mundo" }));
  });

  it("servidor importado sem código ganha um, que fica gravado na pasta, e é registrado", async () => {
    fetchMock.mockReturnValue(reply(404));
    invokeMock.mockResolvedValue(undefined);
    const r = await ensureServerRegistered(info({ shortCode: null }));
    expect(r.newCode).toBe(true);
    expect(r.shortCode).toMatch(/^[A-Z0-9]{6}$/);
    expect(storeCode).toHaveBeenCalledWith("C:/s/Mundo", r.shortCode);
    expect(invokeMock).toHaveBeenCalledWith("register_server_now", expect.objectContaining({ shortCode: r.shortCode }));
  });

  it("sem internet: diz que é a conexão e não tenta registrar", async () => {
    fetchMock.mockRejectedValue(new Error("rede"));
    await expect(ensureServerRegistered(info())).rejects.toMatchObject({ kind: "offline" });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("se o registro falha e a central some do ar, o motivo é a conexão", async () => {
    fetchMock.mockReturnValueOnce(reply(404)).mockRejectedValueOnce(new Error("rede"));
    invokeMock.mockRejectedValue("falhou");
    const err = await ensureServerRegistered(info()).catch((e) => e);
    expect(err).toBeInstanceOf(RegistrationError);
    expect(err.kind).toBe("offline");
  });

  it("se a central responde mas recusa, mostra o que ela disse", async () => {
    fetchMock.mockReturnValue(reply(404));
    invokeMock.mockRejectedValue("nome inválido");
    const err = await ensureServerRegistered(info()).catch((e) => e);
    expect(err.kind).toBe("rejected");
    expect(err.message).toContain("nome inválido");
  });

  it("erro de servidor da central (5xx) não é tratado como 'não registrado'", async () => {
    fetchMock.mockReturnValue(reply(503));
    expect(await isRegisteredOnCentral("ABC123")).toBeNull();
  });
});

describe("mensagem de erro da central", () => {
  it("'Servidor não encontrado' vira uma explicação, pelo código ou pelo texto", () => {
    expect(isServerNotFound(404, { code: "SERVER_NOT_FOUND" })).toBe(true);
    expect(isServerNotFound(404, { message: "Servidor não encontrado." })).toBe(true);
    expect(isServerNotFound(404, { code: "NOT_FOUND", message: "Este servidor não tem ícone." })).toBe(false);
    expect(isServerNotFound(500, { message: "Servidor não encontrado." })).toBe(false);
    expect(centralErrorMessage(404, { code: "SERVER_NOT_FOUND", message: "Servidor não encontrado." }, "x")).not.toContain("Servidor não encontrado.");
  });

  it("qualquer outro erro mantém a mensagem da central, ou o texto padrão", () => {
    expect(centralErrorMessage(409, { message: "Esse link já existe." }, "padrão")).toBe("Esse link já existe.");
    expect(centralErrorMessage(500, null, "padrão")).toBe("padrão");
  });
});
