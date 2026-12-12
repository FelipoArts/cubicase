//! Checagem periódica de atualização feita pelo Rust (fase 2, passo 4 de plans/tray-leve-plan.md).
//!
//! Quem hospeda deixa o Cubicase horas no tray. A interface checava a cada 4 horas, mas só enquanto estivesse viva; com
//! a janela destruída no tray (fase 3) ninguém avisaria que saiu versão nova. Aqui o Rust confere de 4 em 4 horas e, se
//! houver versão nova, manda a notificação "Nova versão do Cubicase" (categoria `updateAvailable`, desligada por padrão).
//!
//! Só AVISA: instalar continua sendo na próxima vez que a pessoa abrir o app (a tela de abertura instala antes de
//! mostrar o app). O banner de dentro do app segue sendo atualizado pela checagem da interface quando a janela existe.
//! Usa a mesma configuração do plugin de atualização (`plugins.updater` em tauri.conf.json).

use std::time::Duration;

use tauri::AppHandle;
use tauri_plugin_updater::UpdaterExt;

/// A abertura do app já checou; esta primeira volta só serve para quem fica horas no tray.
const FIRST_CHECK: Duration = Duration::from_secs(5 * 60);
const EVERY: Duration = Duration::from_secs(4 * 60 * 60);

pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            check_once(&app).await;
            tokio::time::sleep(EVERY).await;
        }
    });
}

async fn check_once(app: &AppHandle) {
    // Sem internet ou sem a configuração do plugin: tenta de novo na próxima volta, em silêncio.
    let Ok(updater) = app.updater() else { return };
    if let Ok(Some(update)) = updater.check().await {
        crate::notifier::update_available(app, &update.version);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confere_de_4_em_4_horas_depois_de_5_minutos() {
        assert_eq!(FIRST_CHECK, Duration::from_secs(300));
        assert_eq!(EVERY, Duration::from_secs(14_400));
    }
}
