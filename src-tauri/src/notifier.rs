//! Notificações do Windows feitas pelo Rust (fase 2, passo 3 de plans/tray-leve-plan.md).
//!
//! As mesmas regras de `src/lib/notificationPrefs.ts` e `src/lib/notifications.ts`, para os avisos que nascem de coisas
//! que o backend já vê e que precisam sair com a janela escondida ou destruída no tray:
//!   servidor no ar / desligou / caiu, backup concluído ou falhou, jogador entrou e pouco espaço no disco.
//! Os outros avisos (instalação pronta, conexão, lag e RAM, atualização, pedidos do painel...) continuam na interface
//! por enquanto — ver o plano.
//!
//! Regras (iguais às da interface):
//!  - só aparece quando a janela do Cubicase NÃO está à frente;
//!  - cada categoria liga/desliga em Configurações > Notificações, e há um interruptor geral;
//!  - o mesmo aviso (categoria + chave) não se repete dentro do cooldown;
//!  - o texto nunca leva códigos de servidor nem endereços (aparece até na tela bloqueada).
//!
//! As preferências moram na interface; ela as copia para `notification_prefs.json` (`set_notification_prefs`), que é o
//! que o Rust lê. O idioma vem do `set_locale` que a interface já envia.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

const SETTINGS_FILE: &str = "notification_prefs.json";
pub const DEFAULT_COOLDOWN_MS: u64 = 30_000;

/// Categorias ligadas por padrão (iguais a NOTIFICATION_CATEGORIES em notificationPrefs.ts). As demais começam desligadas.
const DEFAULT_ON: &[&str] = &[
    "serverState", "serverCrashed", "installDone", "idleShutdown", "remoteStart", "backup", "connection", "guestPrepared", "followedOnline",
];

/// Abaixo disto o aviso de pouco espaço sai (um mundo e os backups crescem rápido).
pub const LOW_DISK_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Quem entra com poucos segundos de diferença vira um aviso só ("3 jogadores entraram").
const JOIN_GROUP: Duration = Duration::from_secs(4);
const DISK_FIRST_CHECK: Duration = Duration::from_secs(60);
const DISK_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    pub enabled: bool,
    #[serde(default)]
    pub categories: HashMap<String, bool>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { enabled: true, categories: HashMap::new() }
    }
}

impl Prefs {
    pub fn category_on(&self, category: &str) -> bool {
        self.categories.get(category).copied().unwrap_or_else(|| DEFAULT_ON.contains(&category))
    }
}

// ---------- regras puras (testáveis) ----------

/// A regra inteira, sem efeitos: igual a `shouldSendNotification` da interface.
pub fn should_send(prefs: &Prefs, category: &str, window_focused: bool, now_ms: u64, last_sent_ms: Option<u64>, cooldown_ms: u64) -> bool {
    if !prefs.enabled || !prefs.category_on(category) {
        return false;
    }
    if window_focused {
        return false;
    }
    if let Some(last) = last_sent_ms {
        if now_ms.saturating_sub(last) < cooldown_ms {
            return false;
        }
    }
    true
}

/// Mesmo formato de `formatBytes` da interface ("812 KB", "4.2 MB", "3.1 GB").
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        return format!("{} KB", (bytes as f64 / 1024.0).round().max(1.0) as u64);
    }
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb < 1024.0 {
        return if mb < 10.0 { format!("{:.1} MB", mb) } else { format!("{} MB", mb.round() as u64) };
    }
    format!("{:.1} GB", mb / 1024.0)
}

/// Nome do servidor para o texto do aviso: o da pasta, ou "Seu servidor" quando não se sabe.
pub fn server_label(server_dir: &str) -> String {
    Path::new(server_dir)
        .file_name()
        .map(|n| n.to_string_lossy().trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| crate::i18n::translate("nt.server.fallback", &[]))
}

// ---------- preferências ----------

fn settings_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_local_data_dir().ok().map(|d| d.join(SETTINGS_FILE))
}

pub fn read_prefs(app: &AppHandle) -> Prefs {
    settings_path(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// A interface avisa a cada mudança (e ao abrir). Só grava se algo mudou.
#[tauri::command]
pub fn set_notification_prefs(app: AppHandle, enabled: bool, categories: HashMap<String, bool>) -> Result<(), String> {
    let next = Prefs { enabled, categories };
    let path = settings_path(&app).ok_or_else(|| "pasta de dados indisponível".to_string())?;
    if path.is_file() && read_prefs(&app) == next {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, serde_json::to_string(&next).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

// ---------- envio ----------

static LAST_SENT: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

fn last_sent() -> &'static Mutex<HashMap<String, u64>> {
    LAST_SENT.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A janela principal está à frente? Escondida, minimizada ou inexistente = não.
fn window_focused(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|w| {
        w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) && !w.is_minimized().unwrap_or(false)
    })
}

/// A categoria está ligada (com o interruptor geral)? Serve para nem fazer o trabalho de um aviso desligado.
fn category_enabled(app: &AppHandle, category: &str) -> bool {
    let prefs = read_prefs(app);
    prefs.enabled && prefs.category_on(category)
}

/// Pede uma notificação. Nunca falha para quem chama: avisar é um extra.
pub fn notify(app: &AppHandle, category: &str, title_key: &str, body_key: &str, args: &[(&str, String)], key: &str, cooldown_ms: u64) {
    let prefs = read_prefs(app);
    let dedupe = format!("{category}:{key}");
    let now = now_ms();
    let last = last_sent().lock().unwrap_or_else(|e| e.into_inner()).get(&dedupe).copied();
    // Confere o que é barato antes de perguntar à janela pelo foco.
    if !should_send(&prefs, category, false, now, last, cooldown_ms) || window_focused(app) {
        return;
    }
    last_sent().lock().unwrap_or_else(|e| e.into_inner()).insert(dedupe, now);
    let title = crate::i18n::translate(title_key, args);
    let body = crate::i18n::translate(body_key, args);
    let _ = app.notification().builder().title(title).body(body).show();
}

// ---------- avisos ----------

pub fn server_online(app: &AppHandle, server_dir: &str) {
    let server = server_label(server_dir);
    notify(app, "serverState", "nt.serverOnline.title", "nt.serverOnline.body", &[("server", server.clone())], &server, DEFAULT_COOLDOWN_MS);
}

pub fn server_stopped(app: &AppHandle, server_dir: &str) {
    let server = server_label(server_dir);
    notify(app, "serverState", "nt.serverStopped.title", "nt.serverStopped.body", &[("server", server.clone())], &server, DEFAULT_COOLDOWN_MS);
}

/// `cause`: a causa já descoberta (título curto), ou nada.
pub fn server_crashed(app: &AppHandle, server_dir: &str, cause: Option<&str>) {
    let server = server_label(server_dir);
    match cause.map(str::trim).filter(|c| !c.is_empty()) {
        Some(cause) => notify(
            app, "serverCrashed", "nt.serverCrashed.title", "nt.serverCrashed.bodyCause",
            &[("server", server.clone()), ("cause", cause.to_string())], &server, 60_000,
        ),
        None => notify(app, "serverCrashed", "nt.serverCrashed.title", "nt.serverCrashed.bodyGeneric", &[("server", server.clone())], &server, 60_000),
    }
}

pub fn backup_done(app: &AppHandle, server_name: &str) {
    notify(app, "backup", "nt.backup.done.title", "nt.backup.done.body", &[("server", server_name.to_string())], &format!("done:{server_name}"), 5 * 60_000);
}

pub fn backup_failed(app: &AppHandle, server_name: &str) {
    notify(app, "backup", "nt.backup.failed.title", "nt.backup.failed.body", &[("server", server_name.to_string())], &format!("failed:{server_name}"), 30 * 60_000);
}

/// Há uma versão nova (a checagem periódica do Rust, ver update_watch.rs). Uma vez por versão a cada 24 horas.
pub fn update_available(app: &AppHandle, version: &str) {
    notify(app, "updateAvailable", "nt.update.title", "nt.update.body", &[("version", version.to_string())], version, 24 * 60 * 60_000);
}

// ---------- jogador entrou ----------

static JOINED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static JOIN_FLUSH_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// Um jogador entrou. Quem entra com poucos segundos de diferença vira um aviso só.
pub fn player_joined(app: &AppHandle, server_dir: &str, player: &str) {
    // Desligado por padrão: não vale nem criar a thread.
    if !category_enabled(app, "playerJoined") {
        return;
    }
    JOINED.lock().unwrap_or_else(|e| e.into_inner()).push(player.to_string());
    if JOIN_FLUSH_SCHEDULED.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    let server = server_label(server_dir);
    std::thread::spawn(move || {
        std::thread::sleep(JOIN_GROUP);
        let joined = std::mem::take(&mut *JOINED.lock().unwrap_or_else(|e| e.into_inner()));
        JOIN_FLUSH_SCHEDULED.store(false, Ordering::SeqCst);
        if joined.is_empty() {
            return;
        }
        let count = app.state::<crate::AppState>().minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner()).len();
        if joined.len() > 1 {
            notify(&app, "playerJoined", "nt.player.many.title", "nt.player.many.body",
                &[("server", server.clone()), ("joined", joined.len().to_string()), ("count", count.to_string())], &server, 15_000);
        } else {
            notify(&app, "playerJoined", "nt.player.one.title", "nt.player.one.body",
                &[("server", server.clone()), ("player", joined[0].clone()), ("count", count.to_string())], &server, 15_000);
        }
    });
}

// ---------- pouco espaço no disco ----------

static DISK_NEXT: Mutex<Option<Instant>> = Mutex::new(None);

/// O servidor começou a subir: a primeira conferência de disco é daqui a um minuto.
pub fn reset_disk_watch() {
    *DISK_NEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + DISK_FIRST_CHECK);
}

/// Chamada a cada volta (~15 s) da thread de amostragem enquanto o servidor roda; confere de 10 em 10 minutos.
pub fn disk_tick(app: &AppHandle, server_dir: &str) {
    let due = {
        let mut next = DISK_NEXT.lock().unwrap_or_else(|e| e.into_inner());
        let at = *next.get_or_insert_with(|| Instant::now() + DISK_FIRST_CHECK);
        if Instant::now() >= at {
            *next = Some(Instant::now() + DISK_EVERY);
            true
        } else {
            false
        }
    };
    if !due || !category_enabled(app, "diskLow") {
        return;
    }
    let Some(free) = crate::pack::free_space_for(Path::new(server_dir)) else { return };
    if free < LOW_DISK_BYTES {
        let server = server_label(server_dir);
        notify(app, "diskLow", "nt.disk.title", "nt.disk.body", &[("server", server.clone()), ("size", format_bytes(free))], &server, 6 * 60 * 60_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs() -> Prefs {
        Prefs::default()
    }

    #[test]
    fn categorias_comecam_como_na_interface() {
        let p = prefs();
        for on in ["serverState", "serverCrashed", "backup", "remoteStart"] {
            assert!(p.category_on(on), "{on} começa ligada");
        }
        for off in ["playerJoined", "performance", "diskLow", "updateAvailable"] {
            assert!(!p.category_on(off), "{off} começa desligada");
        }
    }

    #[test]
    fn escolha_da_pessoa_vale_mais_que_o_padrao() {
        let mut p = prefs();
        p.categories.insert("playerJoined".into(), true);
        p.categories.insert("backup".into(), false);
        assert!(p.category_on("playerJoined"));
        assert!(!p.category_on("backup"));
    }

    #[test]
    fn preferencias_lidas_do_arquivo_da_interface() {
        let p: Prefs = serde_json::from_str(r#"{"enabled":false,"categories":{"backup":false,"diskLow":true}}"#).unwrap();
        assert!(!p.enabled);
        assert!(!p.category_on("backup") && p.category_on("diskLow"));
    }

    #[test]
    fn interruptor_geral_desliga_tudo() {
        let mut p = prefs();
        assert!(should_send(&p, "serverState", false, 1000, None, 30_000));
        p.enabled = false;
        assert!(!should_send(&p, "serverState", false, 1000, None, 30_000));
    }

    #[test]
    fn so_avisa_com_a_janela_fora_de_foco() {
        assert!(!should_send(&prefs(), "serverState", true, 1000, None, 30_000));
        assert!(should_send(&prefs(), "serverState", false, 1000, None, 30_000));
    }

    #[test]
    fn nao_repete_dentro_do_cooldown() {
        let p = prefs();
        assert!(!should_send(&p, "serverState", false, 20_000, Some(1_000), 30_000));
        assert!(should_send(&p, "serverState", false, 31_000, Some(1_000), 30_000));
    }

    #[test]
    fn categoria_desligada_nao_avisa() {
        assert!(!should_send(&prefs(), "playerJoined", false, 1000, None, 30_000));
    }

    #[test]
    fn bytes_no_mesmo_formato_da_interface() {
        assert_eq!(format_bytes(0), "1 KB");
        assert_eq!(format_bytes(800 * 1024), "800 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024 + 300 * 1024), "5.3 MB");
        assert_eq!(format_bytes(250 * 1024 * 1024), "250 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024 + 200 * 1024 * 1024), "3.2 GB");
    }

    #[test]
    fn nome_do_servidor_vem_da_pasta() {
        assert_eq!(server_label(r"C:\servers\Book of Dragons"), "Book of Dragons");
    }

    #[test]
    fn limite_de_pouco_espaco_e_5_gib() {
        assert_eq!(LOW_DISK_BYTES, 5 * 1024 * 1024 * 1024);
    }
}
