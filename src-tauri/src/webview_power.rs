// ============================================================
// Janela escondida no tray = WebView2 avisado de que não está visível
// ============================================================
// Esconder a janela (`hide`) não avisa o WebView2: ele segue desenhando a interface por trás (cerca de 6 MB/s de quadros
// entre os processos e ~1,5% da CPU, medido com o app só no tray). Marcar o controle como invisível faz o Chromium parar
// de renderizar e de animar e deixa os timers lentos, e o nível de memória BAIXO faz o WebView2 soltar caches; o Rust e
// os scripts continuam rodando (backup automático, avisos e sincronização dependem disso — por isso NÃO suspendemos o
// WebView2 com TrySuspend, que pararia tudo). Plano completo em plans/tray-leve-plan.md (fases 0 e 1).
// ============================================================

use tauri::{AppHandle, Manager};

/// Marca a janela principal como visível/invisível para o WebView2 (só no Windows; nas outras plataformas não faz nada).
pub fn set_main_visible(app: &AppHandle, visible: bool) {
  #[cfg(windows)]
  {
    if let Some(win) = app.get_webview_window("main") {
      let _ = win.with_webview(move |wv| unsafe {
        use webview2_com_sys::Microsoft::Web::WebView2::Win32::{
          ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows_core::Interface;
        let controller = wv.controller();
        let _ = controller.SetIsVisible(visible);
        // Fase 1 (plans/tray-leve-plan.md): escondido, pede ao WebView2 o nível de memória BAIXO (ele solta caches);
        // visível de novo, volta ao normal. Os scripts seguem rodando. Precisa do runtime com a ICoreWebView2_19;
        // se não houver, o cast falha e só o `SetIsVisible` acima vale.
        if let Ok(core) = controller.CoreWebView2() {
          if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
            let level = if visible { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW };
            let _ = core19.SetMemoryUsageTargetLevel(level);
          }
        }
      });
    }
  }
  #[cfg(not(windows))]
  {
    let _ = (app, visible);
  }
}

/// Esconde a janela principal para o tray (e para de desenhar).
pub fn hide_main(app: &AppHandle) {
  if let Some(win) = app.get_webview_window("main") {
    let _ = win.hide();
  }
  set_main_visible(app, false);
}

/// Como `show_main`, mas sem puxar o foco (a pessoa está em outro programa e não deve ser interrompida).
pub fn show_main_without_focus(app: &AppHandle) {
  set_main_visible(app, true);
  if let Some(win) = app.get_webview_window("main") {
    let _ = win.show();
  }
}

/// Mostra a janela principal (volta a desenhar antes de aparecer).
pub fn show_main(app: &AppHandle) {
  set_main_visible(app, true);
  if let Some(win) = app.get_webview_window("main") {
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
  }
}
