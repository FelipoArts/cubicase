import { describe, expect, it } from "vitest";
import { samePayload, splashPayload } from "@/lib/startupSplash";

describe("estado da abertura publicado para o splash", () => {
  it("checando: sem progresso nem versão", () => {
    expect(splashPayload({ startup: "checking", phase: "idle", progress: 0, version: null })).toEqual({ phase: "checking", progress: 0, version: null, restarting: false });
  });

  it("atualizando: leva o progresso (limitado a 0–100) e a versão", () => {
    expect(splashPayload({ startup: "updating", phase: "downloading", progress: 42.4, version: "0.8.13" })).toEqual({ phase: "updating", progress: 42, version: "0.8.13", restarting: false });
    expect(splashPayload({ startup: "updating", phase: "downloading", progress: 180, version: "0.8.13" }).progress).toBe(100);
    expect(splashPayload({ startup: "updating", phase: "downloading", progress: -5, version: "0.8.13" }).progress).toBe(0);
  });

  it("instalou e vai reiniciar: 100% e sinal de reinício", () => {
    expect(splashPayload({ startup: "updating", phase: "ready", progress: 97, version: "0.8.13" })).toMatchObject({ progress: 100, restarting: true });
  });

  it("aberto: zera o que sobrou da atualização (falha na instalação, por exemplo)", () => {
    expect(splashPayload({ startup: "open", phase: "error", progress: 60, version: "0.8.13" })).toEqual({ phase: "open", progress: 0, version: null, restarting: false });
  });

  it("não republica o mesmo estado", () => {
    const a = splashPayload({ startup: "updating", phase: "downloading", progress: 10, version: "0.8.13" });
    expect(samePayload(a, { ...a })).toBe(true);
    expect(samePayload(a, { ...a, progress: 11 })).toBe(false);
    expect(samePayload(null, a)).toBe(false);
  });
});
