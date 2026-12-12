import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "@/app/store";
import { t } from "@/i18n";

// ============================================================
// Console do servidor: repor o que a janela perdeu
// ============================================================
// O Rust guarda as últimas linhas do console com um número de ordem (src-tauri/src/console_buffer.rs). A interface
// guarda, junto do histórico, o número da última linha que já tem (`consoleSeq`). Ao voltar (recarga ou, na fase 3, a
// janela recriada depois de destruída no tray), pede só o que veio depois desse número.
// ============================================================

export interface ConsoleLine {
  seq: number;
  line: string;
}

export interface ConsoleChunk {
  lines: ConsoleLine[];
  lastSeq: number;
  /** Algumas linhas saíram do buffer do Rust antes de a interface voltar. */
  gap: boolean;
  /** O número pedido nunca existiu neste processo (o app foi reiniciado): nada a repor. */
  reset: boolean;
}

/** Uma linha ao vivo só entra se for mais nova que a última que a interface já tem (evita repetir o que a reposição trouxe). */
export function isNewConsoleLine(seq: number, lastSeq: number): boolean {
  return seq > lastSeq;
}

/** Linhas que faltam, na ordem, mais o aviso de lacuna. Pura (testável). */
export function planCatchUp(chunk: ConsoleChunk, lastSeq: number, gapText: string): { lines: string[]; seq: number } | null {
  if (chunk.reset) return { lines: [], seq: chunk.lastSeq };
  const fresh = chunk.lines.filter((l) => isNewConsoleLine(l.seq, lastSeq));
  if (fresh.length === 0) return null;
  const lines = fresh.map((l) => l.line);
  return { lines: chunk.gap ? [gapText, ...lines] : lines, seq: fresh[fresh.length - 1].seq };
}

/** Pede ao Rust as linhas que a interface perdeu e as acrescenta ao console do servidor em execução. */
export async function catchUpConsole(): Promise<void> {
  const chunk = await invoke<ConsoleChunk>("get_console_since", { afterSeq: useAppStore.getState().consoleSeq }).catch(() => null);
  if (!chunk) return;
  // Relê o estado DEPOIS de esperar: linhas ao vivo podem ter chegado nesse meio-tempo.
  const state = useAppStore.getState();
  const plan = planCatchUp(chunk, state.consoleSeq, t("app.mc.console.gap"));
  if (!plan) return;
  if (plan.lines.length === 0) {
    state.setConsoleSeq(plan.seq);
    return;
  }
  const target = state.runningServer ?? state.selectedServer;
  if (!target) return;
  state.appendMcLogLines(target, plan.lines, plan.seq);
}
