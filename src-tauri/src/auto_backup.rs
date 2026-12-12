//! Backup automático do mundo, feito no Rust (fase 2, passo 1 de plans/tray-leve-plan.md).
//!
//! Antes, a parada normal, o crash e o "backup de segurança" por tempo eram disparados pela interface (JavaScript), o que
//! exige o WebView2 vivo. Aqui o próprio backend decide e faz: quando o servidor Minecraft encerra (a thread que o
//! monitora chama `on_server_stopped`) e a cada volta da thread de amostragem de recursos (`tick_safety_net`, ~15 s).
//!
//! As preferências (ligado, quantos manter, de quantas em quantas horas) moram na interface (localStorage); a interface
//! as copia para `auto_backup_settings.json` com `set_auto_backup_settings`, que é o que o Rust lê. Sem o arquivo valem
//! os mesmos padrões da interface (ligado, 10 backups, 6 horas).
//!
//! A interface continua responsável por AVISAR (notificação do Windows e diagnóstico): o evento `world-backup` leva
//! `source: "auto"` e `reason` (stop / crash / safety-net). O "backup antes de remover mods" segue na interface, porque
//! nasce de uma ação da pessoa.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const SETTINGS_FILE: &str = "auto_backup_settings.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
    pub retention_count: u32,
    pub safety_net_hours: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, retention_count: 10, safety_net_hours: 6 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    Stop,
    Crash,
    SafetyNet,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Stop => "stop",
            Reason::Crash => "crash",
            Reason::SafetyNet => "safety-net",
        }
    }
}

// ---------- regras puras (testáveis) ----------

/// O backup de segurança vence quando passou o intervalo. 0 hora = desligado (a interface nunca manda 0).
pub fn safety_net_due(elapsed: Duration, hours: u32) -> bool {
    hours > 0 && elapsed >= Duration::from_secs(u64::from(hours) * 3600)
}

/// Pula se o mundo não mudou desde o último backup, exceto em crash (aí sempre tenta: é a hora de ter uma cópia nova).
pub fn should_skip(reason: Reason, last_backed_up: Option<&str>, current: &str) -> bool {
    reason != Reason::Crash && last_backed_up == Some(current)
}

/// Quais arquivos apagar para sobrar só `retention` (os mais novos ficam). `retention` 0 não apaga nada.
pub fn surplus_backups(mut files: Vec<(String, SystemTime)>, retention: u32) -> Vec<String> {
    if retention == 0 {
        return Vec::new();
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));
    files.into_iter().skip(retention as usize).map(|(name, _)| name).collect()
}

// ---------- estado ----------

static PENDING: AtomicUsize = AtomicUsize::new(0);
static LAST_TICK: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_MTIME: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn last_mtime() -> &'static Mutex<HashMap<String, String>> {
    LAST_MTIME.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Conta um backup automático "em andamento ou prestes a começar" enquanto existir; solta sozinho, mesmo com pânico.
struct PendingGuard;

impl PendingGuard {
    fn new() -> Self {
        PENDING.fetch_add(1, Ordering::SeqCst);
        PendingGuard
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

// ---------- preferências ----------

fn settings_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_local_data_dir().ok().map(|d| d.join(SETTINGS_FILE))
}

pub fn read_settings(app: &AppHandle) -> Settings {
    settings_path(app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// A interface avisa a cada mudança (e ao abrir). Só grava se algo mudou.
#[tauri::command]
pub fn set_auto_backup_settings(app: AppHandle, enabled: bool, retention_count: u32, safety_net_hours: u32) -> Result<(), String> {
    let next = Settings { enabled, retention_count, safety_net_hours };
    if read_settings(&app) == next && settings_path(&app).is_some_and(|p| p.is_file()) {
        return Ok(());
    }
    let path = settings_path(&app).ok_or_else(|| "pasta de dados indisponível".to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, serde_json::to_string(&next).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

/// Há um backup automático rodando (ou prestes a começar)? Renomear a pasta do servidor espera isso acabar.
#[tauri::command]
pub fn auto_backup_busy() -> bool {
    PENDING.load(Ordering::SeqCst) > 0
}

// ---------- gatilhos ----------

/// O servidor acabou de encerrar (parada normal ou crash). Chamar ANTES de emitir o status para a interface: assim
/// `auto_backup_busy` já responde "sim" quando ela perceber que o servidor parou.
pub fn on_server_stopped(app: &AppHandle, server_dir: &str, crashed: bool) {
    schedule(app, server_dir, if crashed { Reason::Crash } else { Reason::Stop });
}

/// Zera o relógio do backup de segurança (o servidor começou a subir).
pub fn reset_safety_net() {
    *LAST_TICK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// Só em desenvolvimento: `CUBICASE_SAFETY_NET_SECS=60` troca o intervalo de horas por segundos, para testar o backup
/// de segurança sem esperar horas. Na versão de produção (sem `debug_assertions`) isto nunca existe.
#[cfg(debug_assertions)]
fn debug_interval_override() -> Option<Duration> {
    std::env::var("CUBICASE_SAFETY_NET_SECS").ok()?.trim().parse::<u64>().ok().filter(|s| *s > 0).map(Duration::from_secs)
}
#[cfg(not(debug_assertions))]
fn debug_interval_override() -> Option<Duration> {
    None
}

/// Chamada a cada volta (~15 s) da thread de amostragem enquanto o servidor roda.
pub fn tick_safety_net(app: &AppHandle, server_dir: &str) {
    let hours = read_settings(app).safety_net_hours;
    let due = {
        let mut last = LAST_TICK.lock().unwrap_or_else(|e| e.into_inner());
        let started = *last.get_or_insert_with(Instant::now);
        let reached = match debug_interval_override() {
            Some(interval) => started.elapsed() >= interval,
            None => safety_net_due(started.elapsed(), hours),
        };
        if reached {
            *last = Some(Instant::now());
            true
        } else {
            false
        }
    };
    if due {
        schedule(app, server_dir, Reason::SafetyNet);
    }
}

fn schedule(app: &AppHandle, server_dir: &str, reason: Reason) {
    let guard = PendingGuard::new();
    let app = app.clone();
    let server_dir = server_dir.to_string();
    std::thread::spawn(move || {
        let _guard = guard;
        run(&app, &server_dir, reason);
    });
}

fn run(app: &AppHandle, server_dir: &str, reason: Reason) {
    let settings = read_settings(app);
    if !settings.enabled || server_dir.is_empty() {
        return;
    }
    // Sem mundo ainda (o servidor nunca chegou a rodar): nada a guardar.
    let Ok(Some(current)) = crate::world_last_modified(server_dir.to_string()) else { return };
    let Some(name) = Path::new(server_dir).file_name().map(|n| n.to_string_lossy().to_string()).filter(|n| !n.is_empty()) else {
        return;
    };
    let last = last_mtime().lock().unwrap_or_else(|e| e.into_inner()).get(server_dir).cloned();
    if should_skip(reason, last.as_deref(), &current) {
        return;
    }
    let backups_dir = crate::backups_dir::current_root(app).join(&name);
    // Se der erro, o evento "failed" já foi enviado (e "já tem um backup rodando" não precisa de aviso).
    match crate::run_tracked_backup_as(app, server_dir, &backups_dir.to_string_lossy(), "auto", Some(reason.as_str())) {
        Ok(_) => {
            last_mtime().lock().unwrap_or_else(|e| e.into_inner()).insert(server_dir.to_string(), current);
            prune(&backups_dir, settings.retention_count);
            crate::notifier::backup_done(app, &name);
        }
        // "Já tem um backup rodando" não é falha do mundo: não gera aviso.
        Err(e) if e != crate::tr!("backup.alreadyRunning") => crate::notifier::backup_failed(app, &name),
        Err(_) => {}
    }
}

/// Apaga os backups mais antigos além do limite. Conta todos os .zip da pasta (inclusive manuais e os de antes de
/// resetar/restaurar), como a interface sempre contou. Melhor esforço: nunca atrapalha o backup em si.
fn prune(backups_dir: &Path, retention: u32) {
    let Ok(entries) = std::fs::read_dir(backups_dir) else { return };
    let files: Vec<(String, SystemTime)> = entries
        .flatten()
        .filter(|e| e.path().is_file() && e.path().extension().is_some_and(|x| x == "zip"))
        .filter_map(|e| {
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((e.file_name().to_string_lossy().to_string(), modified))
        })
        .collect();
    for name in surplus_backups(files, retention) {
        let _ = std::fs::remove_file(backups_dir.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn padroes_batem_com_os_da_interface() {
        let s = Settings::default();
        assert!(s.enabled);
        assert_eq!(s.retention_count, 10);
        assert_eq!(s.safety_net_hours, 6);
    }

    #[test]
    fn arquivo_de_preferencias_usa_camel_case() {
        let s: Settings = serde_json::from_str(r#"{"enabled":false,"retentionCount":3,"safetyNetHours":12}"#).unwrap();
        assert_eq!(s, Settings { enabled: false, retention_count: 3, safety_net_hours: 12 });
    }

    #[test]
    fn backup_de_seguranca_so_vence_depois_do_intervalo() {
        assert!(!safety_net_due(Duration::from_secs(6 * 3600 - 1), 6));
        assert!(safety_net_due(Duration::from_secs(6 * 3600), 6));
        assert!(safety_net_due(Duration::from_secs(10 * 3600), 6));
        assert!(!safety_net_due(Duration::from_secs(100 * 3600), 0), "0 hora desliga");
    }

    #[test]
    fn pula_quando_o_mundo_nao_mudou_menos_em_crash() {
        assert!(should_skip(Reason::Stop, Some("t1"), "t1"));
        assert!(should_skip(Reason::SafetyNet, Some("t1"), "t1"));
        assert!(!should_skip(Reason::Crash, Some("t1"), "t1"));
        assert!(!should_skip(Reason::Stop, Some("t1"), "t2"));
        assert!(!should_skip(Reason::Stop, None, "t1"));
    }

    #[test]
    fn poda_mantem_os_mais_novos() {
        let files = vec![("a.zip".to_string(), at(10)), ("c.zip".to_string(), at(30)), ("b.zip".to_string(), at(20)), ("d.zip".to_string(), at(40))];
        let mut gone = surplus_backups(files, 2);
        gone.sort();
        assert_eq!(gone, vec!["a.zip".to_string(), "b.zip".to_string()]);
    }

    #[test]
    fn poda_com_limite_zero_ou_folgado_nao_apaga() {
        let files = vec![("a.zip".to_string(), at(10)), ("b.zip".to_string(), at(20))];
        assert!(surplus_backups(files.clone(), 0).is_empty());
        assert!(surplus_backups(files, 5).is_empty());
    }

    #[test]
    fn contador_de_pendentes_solta_mesmo_com_pânico() {
        let before = PENDING.load(Ordering::SeqCst);
        {
            let _g = PendingGuard::new();
            assert!(PENDING.load(Ordering::SeqCst) > before);
        }
        assert_eq!(PENDING.load(Ordering::SeqCst), before);
    }
}
