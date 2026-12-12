// ============================================================
// Ponte com a janela de abertura (splash) — ver src-tauri/src/splash.rs e public/splash.html
// ============================================================
// O splash é outra janela: ele não enxerga o store do app. Aqui o app principal publica em que pé está a abertura
// (checando, atualizando + %, aberto) para o Rust, e o splash lê de lá. Fora do Tauri (teste, navegador) tudo isso
// é silencioso: nada falha por causa da animação.
// ============================================================

import { invoke } from "@tauri-apps/api/core";
import type { StartupPhase, UpdaterPhase } from "@/app/updater";

export interface SplashPayload {
  phase: StartupPhase;
  /** 0 a 100. */
  progress: number;
  version: string | null;
  /** Já instalou e está reiniciando o app. */
  restarting: boolean;
}

export function splashPayload(s: { startup: StartupPhase; phase: UpdaterPhase; progress: number; version: string | null }): SplashPayload {
  const restarting = s.startup === "updating" && s.phase === "ready";
  const progress = restarting ? 100 : Math.max(0, Math.min(100, Math.round(s.progress)));
  return { phase: s.startup, progress: s.startup === "updating" ? progress : 0, version: s.startup === "updating" ? s.version : null, restarting };
}

export function samePayload(a: SplashPayload | null, b: SplashPayload): boolean {
  return !!a && a.phase === b.phase && a.progress === b.progress && a.version === b.version && a.restarting === b.restarting;
}

export function pushStartupState(p: SplashPayload): void {
  void invoke("set_startup_state", { phase: p.phase, progress: p.progress, version: p.version, restarting: p.restarting }).catch(() => {});
}

/** Liga/desliga a animação de abertura (o Rust lê isso antes de a interface existir; ver splash.rs). */
export function syncSplashEnabled(enabled: boolean): void {
  void invoke("set_splash_enabled", { enabled }).catch(() => {});
}
