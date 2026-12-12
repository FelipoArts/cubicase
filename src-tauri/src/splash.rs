// ============================================================
// Janela de abertura (splash) do Cubicase
// ============================================================
// Ao iniciar, abre uma janelinha centralizada, sem bordas, com o logo animado. A janela principal nasce escondida
// (`visible: false` em tauri.conf.json) e carrega por trás; a abertura só termina quando o front-end avisa que
// acabou a checagem de atualização (estado "open") e a animação já tocou o tempo mínimo — aí a principal aparece.
//
// Quem fala com quem:
//  - o front-end principal (StartupUpdateGate) publica o estado com `set_startup_state` (checando / atualizando + %);
//  - a página do splash (public/splash.html) lê o estado com `get_startup_state` e, quando é hora, chama `splash_done`;
//  - o usuário liga/desliga a animação em Configurações (`set_splash_enabled`): é um arquivo-marcador na pasta de
//    dados, porque o Rust precisa saber ANTES de a interface carregar. Desligada, a principal aparece na hora.
//
// Segurança de abertura: se a janela de abertura não puder ser criada, ou se ninguém a fechar em FAILSAFE_SECS,
// a principal aparece mesmo assim — o app nunca fica preso numa abertura que não termina.
// ============================================================

use std::sync::Mutex;
use std::time::Duration;
use serde::Serialize;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

const SPLASH_LABEL: &str = "splash";
const DISABLED_MARKER: &str = "splash_disabled";
const FAILSAFE_SECS: u64 = 40;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupState {
  /// "checking" | "updating" | "open"
  pub state: String,
  /// 0..=100 (só vale em "updating")
  pub progress: u8,
  pub version: Option<String>,
  pub restarting: bool,
}

impl Default for StartupState {
  fn default() -> Self {
    Self { state: "checking".into(), progress: 0, version: None, restarting: false }
  }
}

#[derive(Default)]
pub struct SplashState(pub Mutex<StartupState>);

fn marker_path(app: &AppHandle) -> Option<std::path::PathBuf> {
  app.path().app_local_data_dir().ok().map(|d| d.join(DISABLED_MARKER))
}

pub fn is_enabled(app: &AppHandle) -> bool {
  match marker_path(app) {
    Some(p) => !p.exists(),
    None => true,
  }
}

/// Mostra a janela principal (e fecha a abertura, se ainda existir). Pode ser chamada mais de uma vez.
pub fn finish(app: &AppHandle) {
  // Se a pessoa já foi para outro programa (a abertura perdeu o foco), a principal aparece sem roubar o foco dele.
  let had_focus = app.get_webview_window(SPLASH_LABEL).map_or(true, |w| w.is_focused().unwrap_or(true));
  if had_focus {
    crate::webview_power::show_main(app);
  } else {
    crate::webview_power::show_main_without_focus(app);
  }
  if let Some(splash) = app.get_webview_window(SPLASH_LABEL) {
    // destroy (e não close): a abertura não pergunta nada a ninguém.
    let _ = splash.destroy();
  }
}

/// A abertura ainda está na tela? Enquanto estiver, mostrar a principal por fora (tray, segunda instância) estragaria a sequência.
pub fn is_showing(app: &AppHandle) -> bool {
  app.get_webview_window(SPLASH_LABEL).is_some()
}

fn open_splash(app: &AppHandle) -> bool {
  // Só em desenvolvimento: CUBICASE_SPLASH_DEMO=update simula uma atualização na abertura, para ver o ícone enchendo.
  let page = if cfg!(debug_assertions) && std::env::var("CUBICASE_SPLASH_DEMO").as_deref() == Ok("update") {
    "splash.html?demo=update"
  } else {
    "splash.html"
  };
  WebviewWindowBuilder::new(app, SPLASH_LABEL, WebviewUrl::App(page.into()))
    .title("Cubicase")
    .inner_size(520.0, 340.0)
    .resizable(false)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    // Sem always_on_top: quem abre o app e vai usar outro programa não pode ter a abertura por cima do que está fazendo.
    .skip_taskbar(true)
    .center()
    .build()
    .is_ok()
}

/// Chamada no setup do app: abre a abertura (ou, se desligada ou impossível, mostra a principal já).
pub fn setup(app: &AppHandle) {
  if !is_enabled(app) || !open_splash(app) {
    finish(app);
    return;
  }
  let app = app.clone();
  tauri::async_runtime::spawn(async move {
    tokio::time::sleep(Duration::from_secs(FAILSAFE_SECS)).await;
    if is_showing(&app) {
      finish(&app);
    }
  });
}

#[tauri::command]
pub fn get_startup_state(state: State<'_, SplashState>) -> StartupState {
  state.0.lock().map(|s| s.clone()).unwrap_or_default()
}

#[tauri::command]
pub fn set_startup_state(state: State<'_, SplashState>, phase: String, progress: u8, version: Option<String>, restarting: bool) {
  if !matches!(phase.as_str(), "checking" | "updating" | "open") {
    return;
  }
  if let Ok(mut s) = state.0.lock() {
    *s = StartupState { state: phase, progress: progress.min(100), version, restarting };
  }
}

#[tauri::command]
pub fn splash_done(app: AppHandle) {
  finish(&app);
}

#[tauri::command]
pub fn is_splash_enabled(app: AppHandle) -> bool {
  is_enabled(&app)
}

#[tauri::command]
pub fn set_splash_enabled(app: AppHandle, enabled: bool) {
  let Some(p) = marker_path(&app) else { return };
  if enabled {
    let _ = std::fs::remove_file(&p);
  } else {
    if let Some(dir) = p.parent() {
      let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&p, b"1");
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn estado_inicial_e_checando() {
    let s = StartupState::default();
    assert_eq!(s.state, "checking");
    assert_eq!(s.progress, 0);
    assert!(!s.restarting);
  }
}
