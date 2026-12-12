import { describe, expect, it } from "vitest";
import { isNewConsoleLine, planCatchUp, type ConsoleChunk } from "@/lib/consoleSync";

const chunk = (over: Partial<ConsoleChunk>): ConsoleChunk => ({ lines: [], lastSeq: 0, gap: false, reset: false, ...over });
const GAP = "[lacuna]";

describe("isNewConsoleLine", () => {
  it("só aceita linha mais nova que a última já guardada", () => {
    expect(isNewConsoleLine(11, 10)).toBe(true);
    expect(isNewConsoleLine(10, 10)).toBe(false);
    expect(isNewConsoleLine(3, 10)).toBe(false);
  });
});

describe("planCatchUp", () => {
  it("devolve só o que falta, na ordem, e o número da última", () => {
    const plan = planCatchUp(chunk({ lines: [{ seq: 8, line: "a" }, { seq: 9, line: "b" }, { seq: 10, line: "c" }], lastSeq: 10 }), 8, GAP);
    expect(plan).toEqual({ lines: ["b", "c"], seq: 10 });
  });

  it("não faz nada quando a interface já viu tudo", () => {
    expect(planCatchUp(chunk({ lines: [{ seq: 5, line: "a" }], lastSeq: 5 }), 5, GAP)).toBeNull();
    expect(planCatchUp(chunk({}), 0, GAP)).toBeNull();
  });

  it("marca a lacuna quando o Rust já tinha jogado linhas fora", () => {
    const plan = planCatchUp(chunk({ gap: true, lines: [{ seq: 90, line: "x" }], lastSeq: 90 }), 3, GAP);
    expect(plan).toEqual({ lines: [GAP, "x"], seq: 90 });
  });

  it("ao reiniciar o app (reset) só ressincroniza o número, sem acrescentar linhas", () => {
    expect(planCatchUp(chunk({ reset: true, lastSeq: 0 }), 800, GAP)).toEqual({ lines: [], seq: 0 });
  });

  it("linhas que chegaram ao vivo durante o pedido não entram duas vezes", () => {
    // a interface já avançou para 9 enquanto esperava a resposta
    const plan = planCatchUp(chunk({ lines: [{ seq: 8, line: "a" }, { seq: 9, line: "b" }, { seq: 10, line: "c" }], lastSeq: 10 }), 9, GAP);
    expect(plan).toEqual({ lines: ["c"], seq: 10 });
  });
});
