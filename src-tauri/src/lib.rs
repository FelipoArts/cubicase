use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;
use std::fs::File;
use std::io::{Write, BufRead, BufReader};
use std::time::{Duration, Instant};
use std::net::TcpStream;
use serde::{Serialize, Deserialize};
use serde_json;
use std::collections::HashMap;
use tauri::{Manager, Emitter};
use tauri::menu::{MenuBuilder, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_fs::FsExt;
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use std::thread;
use std::path::PathBuf;
use sysinfo::{System, Pid};

// Módulos da arquitetura de rede: a API central atua como "controlador" —
// decide o provedor (hoje o P2P, cubicase-link) e emite as credenciais de curta duração
// por sessão; o desktop só executa (ver ProviderManager) e reporta ciclo de
// vida (SessionManager).
#[macro_use]
mod i18n;
mod i18n_messages;
mod api_client;
mod session_manager;
mod provider_manager;
mod job_object;
mod panel_agent;
mod players;
mod pack;
mod hosting;
mod mod_identity;
mod guest_content;
mod mc_report;
mod backups_dir;
mod storage_dirs;
mod firewall;
mod webview_check;
mod owner_secret;
mod server_inspect;
mod upgrade;
mod worlds;
mod perf;
mod account_auth;
mod radmin;
mod auto_backup;
mod console_buffer;
mod notifier;
mod update_watch;
mod splash;
mod webview_power;
#[cfg(test)]
mod tests;

use api_client::{ApiClient, ApiConfig};
use session_manager::SessionManager;
use provider_manager::ProviderManager;

/// Lê (ou cria, na primeira execução) um identificador estável desta instalação,
/// usado para correlacionar chamadas à API central — não é PII, só um UUID local.
fn get_or_create_installation_id(app: &tauri::AppHandle) -> String {
    if let Ok(data_dir) = app.path().app_local_data_dir() {
        let _ = std::fs::create_dir_all(&data_dir);
        let path = data_dir.join("installation_id.txt");
        if let Ok(existing) = std::fs::read_to_string(&path) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let new_id = uuid::Uuid::new_v4().to_string();
        let _ = std::fs::write(&path, &new_id);
        return new_id;
    }
    uuid::Uuid::new_v4().to_string()
}

/// Cria um `Command` já configurado para não abrir uma janela de console visível
/// no Windows. Processos console (como `java.exe`) alocam seu próprio console a
/// menos que `CREATE_NO_WINDOW` seja passado explicitamente — redirecionar
/// stdin/stdout/stderr sozinho não evita isso.
fn silent_command(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Linha do log com data e hora LOCAIS legíveis (antes era só o número UNIX, impossível de situar no tempo).
fn format_log_line(now: chrono::DateTime<chrono::Local>, message: &str) -> String {
    format!("[{}] {}\n", now.format("%Y-%m-%d %H:%M:%S"), message)
}

/// Separador gravado uma vez por execução do app: o arquivo é acumulativo e sem isto não dá para ver
/// onde uma sessão termina e a próxima começa.
fn session_banner(now: chrono::DateTime<chrono::Local>, version: &str) -> String {
    format!(
        "\n======== Cubicase {} iniciado em {} ========\n",
        version,
        now.format("%Y-%m-%d %H:%M:%S")
    )
}

fn log_to_file(app: &tauri::AppHandle, message: &str) {
    static BANNER: std::sync::Once = std::sync::Once::new();
    let now = chrono::Local::now();
    let mut formatted = String::new();
    BANNER.call_once(|| formatted.push_str(&session_banner(now, &app.package_info().version.to_string())));
    formatted.push_str(&format_log_line(now, message));

    // 1. Tenta gravar na pasta do executável (se tiver permissão)
    let mut written = false;
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let log_path = exe_dir.join("cubeforge_debug.log");
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                if file.write_all(formatted.as_bytes()).is_ok() {
                    written = true;
                }
            }
        }
    }

    // 2. Se falhar, grava no AppData
    if !written {
        if let Ok(data_dir) = app.path().app_local_data_dir() {
            let _ = std::fs::create_dir_all(&data_dir);
            let log_path = data_dir.join("cubeforge_debug.log");
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = file.write_all(formatted.as_bytes());
            }
        }
    }
}

#[derive(Default)]
struct AppState {
    // Processo sidecar de rede (cubicase-link)
    sidecar_process: Mutex<Option<CommandChild>>,
    is_mock_active: Mutex<bool>,

    // Mesmo padrão de minecraft_stop_requested abaixo, mas para o sidecar de rede:
    // diferencia "usuário pediu para desconectar" de "o sidecar morreu sozinho"
    // no handler de CommandEvent::Terminated, para não reportar uma desconexão
    // manual como se fosse um erro de rede na Central de Diagnósticos.
    network_stop_requested: AtomicBool,

    // Causa específica do último erro fatal do sidecar Go (auth inválida, sem
    // internet, hostname duplicado, porta ocupada, etc), extraída do JSON
    // estruturado `{"error": "<código>", "detail": "..."}` que o Go agora imprime
    // no stdout antes de sair. Guarda (título, mensagem) já traduzidos para o
    // usuário; consumida pelo handler de CommandEvent::Terminated para não
    // duplicar um segundo aviso genérico sobre o mesmo evento.
    network_last_error: Mutex<Option<(String, String)>>,

    // Processo do servidor Minecraft (java.exe), rodando sob um pseudo-terminal
    // (ver início de start_minecraft_server) em vez de um pipe simples — Forge
    // (e potencialmente outros mod loaders) faz buffering em bloco da própria
    // saída quando detecta que não está conectado a um terminal de verdade,
    // então mensagens esparsas (chat, comandos) durante o jogo nunca chegavam
    // a ser descarregadas do buffer; só a rajada de mensagens do boot, densa o
    // bastante pra encher o buffer sozinha, aparecia. Um PTY faz o processo
    // achar que está mesmo num terminal, e ele volta a dar flush por linha.
    // stdin é guardado separadamente pois o child não é Clone.
    minecraft_process: Mutex<Option<Box<dyn portable_pty::Child + Send>>>,
    minecraft_stdin: Mutex<Option<Box<dyn std::io::Write + Send>>>,
    
    // Porta do Minecraft do servidor que este app hospeda (0 = nenhum): publicada no heartbeat junto do IP do
    // Radmin, para o convidado saber onde conectar nesse plano B.
    minecraft_port: AtomicU16,

    // Flag atômica para saber se a parada foi solicitada pelo usuário
    // (diferencia parada limpa de crash). Usamos AtomicBool em vez de Mutex<bool>
    // para evitar qualquer potencial deadlock com o lock de minecraft_process.
    minecraft_stop_requested: AtomicBool,

    // Flag que indica se o servidor Minecraft já ficou online pelo menos uma vez
    // durante esta sessão. Usada pela thread de polling TCP para não emitir "crashed"
    // quando o servidor é parado após já ter ficado online (a thread de polling TCP
    // pode ainda estar rodando se nunca conseguiu conectar via TCP, mas o servidor
    // já foi detectado como online pelo stdout "Done (").
    minecraft_was_online: AtomicBool,

    // Causa específica do último crash detectada por padrões conhecidos no
    // stdout/stderr do processo Java (OutOfMemoryError, UnsupportedClassVersionError,
    // BindException, EULA não aceito, etc). Guarda (código, título, mensagem); é lida
    // e limpa pela thread de monitoramento ao detectar que o processo encerrou,
    // para emitir um diagnóstico específico em vez do "crashed" genérico.
    minecraft_last_error: Mutex<Option<(String, String, String)>>,

    // Evita rodar o shutdown gracioso (parar MC, parar mesh, notificar API) mais de
    // uma vez, caso o usuário clique "Sair" no tray mais de uma vez rapidamente.
    is_shutting_down: AtomicBool,

    // shortCode do servidor atualmente registrado na API Central (se houver).
    // Usado no shutdown gracioso para notificar a API de que o servidor ficou
    // offline mesmo quando o fechamento acontece antes de qualquer heartbeat do JS.
    //
    // Arc (não só Mutex) porque o mesmo ponteiro também é compartilhado com a
    // thread do servidor HTTP do registro (ver start_registry_http_server em
    // run()) — ela precisa saber, sem depender de AppHandle/Tauri, qual
    // shortCode/pasta correspondem ao servidor que ESTE host está hospedando
    // agora, pra responder "GET /mods" só para quem pedir o código certo.
    active_short_code: Arc<Mutex<Option<String>>>,

    // Pasta do servidor local correspondente a `active_short_code` — é dela
    // que a rota "GET /mods" (mesh) lê a pasta mods/ pra montar a lista
    // exposta ao convidado. Atualizada junto de active_short_code em
    // sync_register_server (ver comentário lá).
    active_server_dir: Arc<Mutex<Option<String>>>,

    // ConnectionSession ativa (host ou guest) na rede mesh — dono do session_id
    // usado para encerrar a sessão no fim (ver stop_network_node_internal e
    // graceful_shutdown_and_exit). None
    // quando não há nó de rede ativo ou quando o provedor ativo é o Mock local
    // (que não fala com a API central).
    active_session_manager: Mutex<Option<Arc<SessionManager>>>,

    // Papel ("host"/"guest") do nó de rede atualmente ativo nesta instalação
    // (None se nenhum). Esta instância só suporta UM nó de rede por vez —
    // start_network_node sempre encerra o anterior antes de abrir um novo (ver
    // stop_network_node_internal). Sem este guard, iniciar como convidado
    // enquanto a rede mesh do host estivesse de pé derrubava o host em
    // silêncio (a UI da aba Host nem ficava sabendo, porque ela lê o mesmo
    // netStatus/isStarting compartilhado no frontend).
    active_network_mode: Mutex<Option<String>>,

    // Última amostra de RAM/CPU do sistema (e do processo java.exe), atualizada
    // pela thread de amostragem periódica enquanto o servidor está rodando.
    // Usada tanto para o evento "mc-resource-sample" (indicador de saúde na UI)
    // quanto para enriquecer o diagnóstico de crash com o retrato de hardware
    // pouco antes do problema (ver ResourceSample).
    minecraft_last_resource_sample: Mutex<Option<ResourceSample>>,

    // Nomes dos jogadores atualmente conectados ao servidor Minecraft, mantidos
    // a partir das mesmas mensagens padrão do servidor ("X joined/left the game")
    // que o frontend já usa para o painel de Jogadores (ver listener de
    // "minecraft-log" em page.tsx) — não há RCON/consulta de estado disponível.
    // Serve de fonte para o heartbeat da ConnectionSession reportar currentPlayers
    // de verdade à API Central em vez do valor fixo que existia antes.
    minecraft_online_players: Mutex<std::collections::HashSet<String>>,

    // Wake-on-demand (Cubicase Plus) — ver seção dedicada perto de
    // arm_wake_on_demand/spawn_sleeping_loop. `Some` cobre TANTO a fase
    // "dormindo" quanto "já acordou e está hospedando" (só vira `None` ao
    // desarmar) — é o que o auto-shutdown por inatividade (dentro do loop de
    // heartbeat "online") lê pra saber se deve contar inatividade.
    wake_on_demand: Mutex<Option<Arc<WakeOnDemandConfig>>>,
    // Bumped a cada arma/desarma/reentrada em espera — task solta do loop de
    // espera confere isso a cada tick pra saber se ainda é "a atual" (mesmo
    // padrão de sinalização por flag já usado neste arquivo, sem precisar
    // guardar um JoinHandle em lugar nenhum).
    wake_loop_generation: AtomicU64,

    // "Manter ligado" pedido pelo frontend — consumido (setado de volta a
    // false) no próximo tick do loop de heartbeat "online".
    idle_shutdown_reset_requested: AtomicBool,

    // IP virtual do nó de rede atual enquanto a malha está de fato online (o
    // sidecar já reportou o IP). Diferente de `sidecar_process.is_some()`, que é
    // verdadeiro desde o spawn, ANTES de a malha conectar — o orquestrador de
    // hospedagem (ver hosting.rs) precisa dessa distinção para saber se os
    // amigos já conseguem entrar. Setado onde "network-status: online" é
    // emitido; limpo no Terminated do sidecar e em stop_network_node_internal.
    network_ip: Mutex<Option<String>>,

    // Estado da hospedagem unificada (servidor + rede) — ver hosting.rs.
    hosting: Mutex<hosting::HostingRuntime>,

    // Serializa as operações de ciclo de vida da hospedagem (iniciar, parar,
    // derrubar após crash): sem isso, um teardown lento (crash) podia terminar
    // DEPOIS de o usuário já ter parado e iniciado de novo, e encerrar a sessão
    // nova. Async porque é mantido durante awaits; ver hosting.rs.
    hosting_lifecycle: tokio::sync::Mutex<()>,

    // Número do sidecar de rede atual (incrementa a cada spawn). Os eventos de
    // um sidecar ANTIGO que chegam depois de um novo já ter subido (reinício do
    // túnel) precisam ser reconhecidos como obsoletos e não mexer no estado.
    sidecar_generation: AtomicU64,

    // O usuário parou o servidor à mão com o wake-on-demand armado: a espera fica
    // PAUSADA (ninguém consegue acordá-lo) até ele iniciar de novo ou clicar em
    // "Voltar à espera". Vai no snapshot da hospedagem para a UI deixar claro.
    wake_paused: AtomicBool,
}

/// Retrato de RAM/CPU do sistema (e do processo do servidor) em um instante,
/// usado para diferenciar "pouca RAM alocada mas o PC tem de sobra" de
/// "o computador não tem RAM/CPU suficiente" nos diagnósticos de OOM e lag.
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct ResourceSample {
    total_ram_mb: u64,
    available_ram_mb: u64,
    cpu_usage_percent: f32,
    /// Núcleos lógicos da máquina (o uso de CPU do processo é a SOMA dos núcleos: até 100 × núcleos).
    cpu_cores: usize,
    /// RAM máxima dada ao servidor (-Xmx), em MB.
    allocated_ram_mb: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_ram_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_cpu_percent: Option<f32>,
}

#[derive(Serialize, Deserialize, Clone)]
struct NetworkSession {
    provider: String,
    credentials: serde_json::Value,
}

#[derive(Serialize, Clone)]
struct NetworkStatusPayload {
    status: String,
    ip: Option<String>,
}

/// Tipo de caminho da conexão P2P (direct-v4, direct-v6, punched) e latência em ms.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct NetworkPathPayload {
    path: String,
    rtt_ms: Option<i64>,
}

#[derive(Serialize, Clone)]
struct NetworkLogPayload {
    message: String,
    is_error: bool,
}

/// Linhas `{"info":"..."}` do sidecar viram só o texto; qualquer outra linha passa como veio.
fn friendly_sidecar_line(line: &str) -> String {
    if line.starts_with('{') && line.contains("\"info\"") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(msg) = v.get("info").and_then(|m| m.as_str()) {
                return msg.to_string();
            }
        }
    }
    line.to_string()
}

/// Traduz o código de erro estruturado emitido pelo sidecar Go (ver main.go,
/// para um título/mensagem amigáveis no idioma atual do app (ver i18n.rs).
fn map_sidecar_error_code(code: &str, detail: &str) -> (String, String) {
    match code {
        "config_missing" | "config_read_failed" | "config_decode_failed" => (
            tr!("sidecar.config.title"),
            tr!("sidecar.config.message"),
        ),
        "listen_local_failed" => (
            tr!("sidecar.listenLocal.title"),
            tr!("sidecar.listenLocal.message", detail = detail),
        ),
        "room_full" => (tr!("sidecar.roomFull.title"), tr!("sidecar.roomFull.message")),
        "token_expired" => (tr!("sidecar.tokenExpired.title"), tr!("sidecar.tokenExpired.message")),
        other => (
            tr!("sidecar.other.title"),
            if detail.is_empty() {
                tr!("sidecar.other.code", code = other)
            } else {
                detail.to_string()
            },
        ),
    }
}

/// Traduz um código de AVISO (não-fatal) emitido pelo sidecar Go — diferente de
/// `map_sidecar_error_code`, não significa que o processo vai sair, só que algo
/// está degradado e o usuário deveria saber (ver startGuestHealthCheck em main.go).
fn map_sidecar_warning_code(code: &str, detail: &str) -> (String, String) {
    match code {
        "host_unreachable" => (
            tr!("sidecar.hostUnreachable.title"),
            tr!("sidecar.hostUnreachable.message"),
        ),
        "signal_unreachable" | "signal_lost" => (tr!("sidecar.signal.title"), tr!("sidecar.signal.message")),
        "connection_lost" | "peer_failed" => (tr!("sidecar.connLost.title"), tr!("sidecar.connLost.message")),
        "mods_proxy_unavailable" => (tr!("sidecar.modsProxy.title"), tr!("sidecar.modsProxy.message")),
        other => (
            tr!("sidecar.warn.title"),
            if detail.is_empty() {
                tr!("sidecar.other.code", code = other)
            } else {
                detail.to_string()
            },
        ),
    }
}

/// Itens do menu do tray, guardados para retraduzir quando o idioma muda.
struct TrayMenuItems {
  show: MenuItem<tauri::Wry>,
  quit: MenuItem<tauri::Wry>,
}

/// Recebe do front o idioma efetivo (`pt-BR` | `en`) — na inicialização e a cada troca —
/// e passa a devolver erros/diagnósticos/logs nesse idioma (ver i18n.rs).
#[tauri::command]
fn set_locale(app: tauri::AppHandle, locale: String) {
  let applied = i18n::set_locale(&locale);
  log_to_file(&app, &format!("[i18n] Idioma do backend: {:?}", applied));
  if let Some(items) = app.try_state::<TrayMenuItems>() {
    let _ = items.show.set_text(tr!("tray.show"));
    let _ = items.quit.set_text(tr!("tray.quit"));
  }
}

async fn start_network_node_impl(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    mode: String,
    short_code: String,
    local_port: u16,
) -> Result<(), String> {
    log_to_file(&app, &format!("=== INÍCIO DE CONEXÃO (Modo: {}, shortCode: {}, Porta Local: {}) ===", mode, short_code, local_port));

    // 0. Recusar troca de papel com um nó de outro modo ainda ativo. Hospedar
    // e entrar como convidado ao mesmo tempo NÃO é suportado nesta mesma
    // instalação (é uma única identidade de rede mesh por processo) — sem
    // este guard, start_network_node simplesmente encerrava o nó anterior
    // (linha abaixo) sem avisar, e a aba Host continuava mostrando "Parar
    // Rede Mesh" como se sua própria rede ainda estivesse de pé.
    let active_now = state.active_network_mode.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if network_role_conflict(active_now.as_deref(), &mode) {
        if let Some(active_mode) = active_now {
            let role_name = |m: &str| if m == "host" { tr!("net.role.host") } else { tr!("net.role.guest") };
            let msg = tr!(
                "net.roleConflict",
                active = role_name(&active_mode),
                requested = role_name(&mode),
                port = local_port,
            );
            log_to_file(&app, &msg);
            return Err(msg);
        }
    }

    // 1. Parar qualquer nó que já esteja rodando (e encerrar/revogar a
    // ConnectionSession anterior, se houver)
    stop_network_node_internal(&app, &state).await?;
    *state.active_network_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(mode.clone());
    log_to_file(&app, "[start_network_node] Nó anterior encerrado, preparando novo nó...");

    // 2. Opt-in de desenvolvimento: se existir um `network_session.json` local
    // com "provider":"mock", usa o provedor simulado direto, sem tocar na API
    // central (ver CLAUDE.md — Mock provider). É a ÚNICA
    // função desse arquivo agora; ele nunca mais serve de fallback silencioso
    // para credenciais reais (isso causava falhas incompreensíveis fora da
    // máquina de dev, já que o arquivo nunca vai para o instalador).
    let mock_override = load_local_mock_session(&app);

    if let Some(session) = mock_override {
        log_to_file(&app, "[MOCK] network_session.json local com provider=mock encontrado — usando provedor simulado.");
        *state.is_mock_active.lock().unwrap_or_else(|e| e.into_inner()) = true;

        let app_clone = app.clone();
        let fake_ip = session.credentials.get("fakeIp")
            .and_then(|v| v.as_str())
            .unwrap_or("100.99.99.99")
            .to_string();

        tauri::async_runtime::spawn(async move {
            let _ = app_clone.emit("network-log", NetworkLogPayload {
                message: tr!("net.mock.starting"),
                is_error: false,
            });
            tokio::time::sleep(Duration::from_millis(600)).await;

            let _ = app_clone.emit("network-log", NetworkLogPayload {
                message: tr!("net.mock.authenticating"),
                is_error: false,
            });
            tokio::time::sleep(Duration::from_millis(800)).await;

            let _ = app_clone.emit("network-log", NetworkLogPayload {
                message: tr!("net.mock.registered", ip = fake_ip),
                is_error: false,
            });
            let _ = app_clone.emit("network-log", NetworkLogPayload {
                message: tr!("net.mock.proxy", port = local_port),
                is_error: false,
            });

            // Um stop dentro dos ~1,4 s de "autenticação" simulada desliga o mock:
            // não anunciar IP de uma rede que já foi parada.
            if *app_clone.state::<AppState>().is_mock_active.lock().unwrap_or_else(|e| e.into_inner()) {
                *app_clone.state::<AppState>().network_ip.lock().unwrap_or_else(|e| e.into_inner()) = Some(fake_ip.clone());
            }
            let _ = app_clone.emit("network-status", NetworkStatusPayload {
                status: "online".to_string(),
                ip: Some(fake_ip),
            });
        });

        return Ok(());
    }

    // 3. Caminho real: a API central decide o provedor e minta uma credencial
    // de curta duração específica desta sessão (ver session_manager.rs).
    log_to_file(&app, "[start_network_node] Sem mock — preparando ApiClient/SessionManager...");
    let installation_id = get_or_create_installation_id(&app);
    let api = Arc::new(ApiClient::new(ApiConfig { installation_id, ..Default::default() }));
    let session_manager = Arc::new(SessionManager::new(api));
    *state.active_session_manager.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_manager.clone());

    log_to_file(&app, "[start_network_node] Solicitando ConnectionSession à API central...");
    // Único transporte: P2P (cubicase-link). A API recusa pedidos sem este launcher (apps antigos).
    let launcher_arg = Some("link-v1");
    let started = session_manager.start_with(&short_code, &mode, local_port, launcher_arg).await;
    let session_resp = started.map_err(|e| {
        let err_msg = tr!("net.credentialsFailed", error = e);
        log_to_file(&app, &err_msg);
        err_msg
    })?;
    if session_resp.launcher != "link-v1" {
        // A API devolveu outro provedor (servidor mais antigo que o app): não há como conectar.
        let msg = tr!("net.link.unsupported");
        log_to_file(&app, &msg);
        return Err(msg);
    }
    session_manager.set_waiting_provider().map_err(|e| {
        log_to_file(&app, &format!("Erro interno de estado da sessão: {}", e));
        e
    })?;

    // 4. Executar via ProviderManager (sabe qual sidecar iniciar a partir de
    // `session.launcher` — hoje só "link-v1" — sem o desktop precisar saber o
    // formato das credenciais, que continuam opacas aqui).
    log_to_file(&app, &format!("Iniciando provedor (launcher: {})...", session_resp.launcher));
    let provider_manager = ProviderManager::new();
    let (child, mut rx) = provider_manager.start_provider(&app, &session_resp, &mode, local_port).await.map_err(|e| {
        log_to_file(&app, &format!("Erro ao iniciar provedor: {}", e));
        e
    })?;

    // Amarrar ao job object: se o app morrer (fechado ou finalizado à força),
    // o Windows mata este sidecar junto em vez de deixá-lo órfão.
    job_object::track_process(child.pid());

    // Guardar o processo filho no estado global
    *state.sidecar_process.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    let my_sidecar_gen = state.sidecar_generation.fetch_add(1, Ordering::SeqCst) + 1;

    {
        // Escutar eventos do sidecar
        let app_clone = app.clone();
        let session_manager_events = session_manager.clone();
        tauri::async_runtime::spawn(async move {
            log_to_file(&app_clone, "Iniciando escuta de eventos do sidecar.");
            while let Some(event) = rx.recv().await {
                match event {
                    CommandEvent::Stdout(line_bytes) => {
                        let line = String::from_utf8_lossy(&line_bytes).to_string();
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        
                        log_to_file(&app_clone, &format!("[Sidecar-Stdout] {}", trimmed));
                        
                        // Tipo de caminho da conexão P2P (direto) + latência: vai para a UI, não para o log cru.
                        if trimmed.starts_with('{') && trimmed.contains("\"path\"") {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(path) = v.get("path").and_then(|p| p.as_str()) {
                                    let _ = app_clone.emit("network-path", NetworkPathPayload {
                                        path: path.to_string(),
                                        rtt_ms: v.get("rttMs").and_then(|r| r.as_i64()),
                                    });
                                    continue;
                                }
                            }
                        }

                        // Parsear status do sidecar Go
                        if trimmed.starts_with('{') && trimmed.contains("\"status\"") {
                            if let Ok(status_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(status_str) = status_val.get("status").and_then(|v| v.as_str()) {
                                    if status_str == "online" {
                                        let ip_str = status_val.get("ip").and_then(|v| v.as_str()).map(|s| s.to_string());
                                        log_to_file(&app_clone, &format!("Rede mesh online! IP virtual: {:?}", ip_str));
                                        // Só o sidecar ATUAL publica o IP (um antigo, já substituído, não).
                                        let state_now = app_clone.state::<AppState>();
                                        if state_now.sidecar_generation.load(Ordering::SeqCst) == my_sidecar_gen {
                                            *state_now.network_ip.lock().unwrap_or_else(|e| e.into_inner()) = ip_str.clone();
                                        }
                                        let _ = app_clone.emit("network-status", NetworkStatusPayload {
                                            status: "online".to_string(),
                                            ip: ip_str.clone(),
                                        });

                                        // Transporte P2P: a presença do host é a própria sala de sinalização — sem PATCH à API
                                        // nem heartbeats; só o estado local da sessão avança para Online.
                                        if let Err(e) = session_manager_events.set_online_local() {
                                            log_to_file(&app_clone, &format!("[SessionManager] Estado local da sessão P2P: {}", e));
                                        }
                                    }
                                }
                            }
                        }

                        // Parsear erro fatal estruturado do sidecar Go (ver fatalWithCode em main.go).
                        // Diferente do "status", isso chega pouco antes do processo sair — guardamos
                        // a causa para o handler de Terminated usar em vez do aviso genérico.
                        if trimmed.starts_with('{') && trimmed.contains("\"error\"") {
                            if let Ok(err_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(code) = err_val.get("error").and_then(|v| v.as_str()) {
                                    let detail = err_val.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                                    let (title, message) = map_sidecar_error_code(code, detail);
                                    log_to_file(&app_clone, &format!("[Sidecar] Erro estruturado: código={}, detail={}", code, detail));
                                    *app_clone.state::<AppState>().network_last_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((title.clone(), message.clone()));
                                    // Token de sinalização vencido (sessão muito longa): o app recria a sessão sozinho,
                                    // então é só um aviso — não um erro crítico.
                                    let level = if code == "token_expired" { "warning" } else { "critical" };
                                    let _ = app_clone.emit("network-diagnostic", DiagnosticPayload {
                                        level: level.to_string(),
                                        title,
                                        message,
                                        detail: if detail.is_empty() { None } else { Some(detail.to_string()) },
                                        code: Some(code.to_string()),
                                        crash_report_text: None,
                                        crash_report_file: None,
                                        resource_snapshot: None,
                                        allocated_ram_mb: None,
                                    });
                                }
                            }
                        }

                        // Aviso não-fatal do sidecar Go (ex: host inalcançável na malha durante
                        // uma sessão de guest já estabelecida — ver startGuestHealthCheck em
                        // main.go). Diferente do bloco "error" acima, isso NÃO precede a saída
                        // do processo: o túnel continua de pé tentando se recuperar sozinho.
                        if trimmed.starts_with('{') && trimmed.contains("\"warning\"") {
                            if let Ok(warn_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(code) = warn_val.get("warning").and_then(|v| v.as_str()) {
                                    let detail = warn_val.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                                    let (title, message) = map_sidecar_warning_code(code, detail);
                                    log_to_file(&app_clone, &format!("[Sidecar] Aviso: código={}, detail={}", code, detail));
                                    // Durante um "parar" pedido pelo usuário, o sidecar avisa que a sala caiu (fomos nós que a
                                    // apagamos): fica só no log, sem notificação.
                                    if !app_clone.state::<AppState>().network_stop_requested.load(Ordering::SeqCst) {
                                        let _ = app_clone.emit("network-diagnostic", DiagnosticPayload {
                                            level: "warning".to_string(),
                                            title,
                                            message,
                                            detail: if detail.is_empty() { None } else { Some(detail.to_string()) },
                                            code: Some(code.to_string()),
                                            crash_report_text: None,
                                            crash_report_file: None,
                                            resource_snapshot: None,
                                            allocated_ram_mb: None,
                                        });
                                    }
                                }
                            }
                        }

                        // Recuperação de um aviso anterior (ex: host voltou a responder).
                        if trimmed.starts_with('{') && trimmed.contains("\"recovered\"") {
                            if let Ok(rec_val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if let Some(code) = rec_val.get("recovered").and_then(|v| v.as_str()) {
                                    log_to_file(&app_clone, &format!("[Sidecar] Recuperado: {}", code));
                                    let _ = app_clone.emit("network-log", NetworkLogPayload {
                                        message: tr!("net.hostReconnected"),
                                        is_error: false,
                                    });
                                }
                            }
                        }

                        let display_message = friendly_sidecar_line(trimmed);

                        if !display_message.is_empty() {
                            let _ = app_clone.emit("network-log", NetworkLogPayload {
                                message: display_message,
                                is_error: false,
                            });
                        }
                    }
                    CommandEvent::Stderr(line_bytes) => {
                        let line = String::from_utf8_lossy(&line_bytes).to_string();
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log_to_file(&app_clone, &format!("[Sidecar-Stderr] {}", trimmed));
                            // O sidecar Go usa stderr para logs informativos próprios.
                            // Marcamos como is_error=false para não poluir a interface com [ERR].
                            // Mensagens verdadeiramente críticas (como falhas de conexão) são
                            // emitidas via stdout como JSON.
                            let _ = app_clone.emit("network-log", NetworkLogPayload {
                                message: trimmed.to_string(),
                                is_error: false,
                            });
                        }
                    }
                    CommandEvent::Terminated(payload) => {
                        log_to_file(&app_clone, &format!("[Sidecar-Terminated] Código: {:?}", payload.code));
                        let app_state = app_clone.state::<AppState>();
                        // Este Terminated é de um sidecar que JÁ foi substituído por outro
                        // (reinício do túnel)? Então o estado global agora pertence ao novo:
                        // limpar handle/IP ou emitir "offline" derrubaria uma rede boa.
                        let is_current = app_state.sidecar_generation.load(Ordering::SeqCst) == my_sidecar_gen;
                        if is_current {
                            // Limpar o handle guardado no estado global — sem isso, get_system_status
                            // continua reportando a rede como "online" para sempre após o sidecar morrer.
                            *app_state.sidecar_process.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            *app_state.network_ip.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        }
                        // Diferenciar "usuário pediu para desconectar" (network_stop_requested)
                        // de "o sidecar morreu sozinho" (crash real) para não marcar uma
                        // desconexão manual como erro na Central de Diagnósticos.
                        let was_requested = app_state.network_stop_requested.swap(false, Ordering::SeqCst);
                        // Sidecar morreu sozinho (não foi um stop pedido pelo usuário): registra
                        // a falha na ConnectionSession para a API poder revogar a credencial —
                        // se fosse um stop explícito, stop_network_node_internal já cuidou disso.
                        if !was_requested {
                            let sm = session_manager_events.clone();
                            tauri::async_runtime::spawn(async move {
                                sm.set_failed(session_manager::TerminationReason::ProviderError, "sidecar terminou inesperadamente").await;
                            });
                        }
                        // Causa específica já reportada via "network-diagnostic" enquanto o
                        // sidecar ainda rodava (ver parsing do stdout acima)? Se sim, evitar
                        // duplicar um segundo aviso genérico sobre o mesmo evento.
                        if !is_current {
                            log_to_file(&app_clone, "[Sidecar-Terminated] Sidecar antigo (já substituído) — estado atual preservado.");
                            continue;
                        }
                        let known_cause = app_state.network_last_error.lock().unwrap_or_else(|e| e.into_inner()).take();
                        let _ = app_clone.emit("network-status", NetworkStatusPayload {
                            status: "offline".to_string(),
                            ip: None,
                        });
                        if was_requested {
                            let _ = app_clone.emit("network-log", NetworkLogPayload {
                                message: tr!("net.meshDisconnected"),
                                is_error: false,
                            });
                        } else if let Some((title, _)) = known_cause {
                            let _ = app_clone.emit("network-log", NetworkLogPayload {
                                message: tr!("net.closed", title = title),
                                is_error: false,
                            });
                        } else {
                            let _ = app_clone.emit("network-log", NetworkLogPayload {
                                message: tr!("net.closedUnexpected", code = format!("{:?}", payload.code)),
                                is_error: true,
                            });
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    Ok(())
}

/// Timeout de segurança por tentativa: um teste real já mostrou
/// start_network_node_impl (especificamente session_manager.start() lá
/// dentro) travando por MINUTOS sem nunca completar nem falhar — nenhum
/// erro, nenhum timeout interno disparando, só um comando novo vindo do
/// frontend (ex.: reabrir a UI) "destravando" e fazendo a MESMA chamada
/// funcionar em segundos logo em seguida. Sem conseguir confirmar a causa
/// exata remotamente, a defesa possível é: nunca deixar essa chamada travar
/// pra sempre, e reaproveitar o padrão observado (tentar de novo já
/// resolve). Usado tanto pelo comando `start_network_node` (clique normal de
/// "Hospedar"/"Entrar" — era o caminho que ainda NÃO tinha essa proteção)
/// quanto por wake_from_sleep (Cubicase Plus).
const NETWORK_TIMEOUT: Duration = Duration::from_secs(45);
const NETWORK_MAX_ATTEMPTS: u32 = 3;

async fn start_network_node_with_retry(
    app: tauri::AppHandle,
    mode: String,
    short_code: String,
    local_port: u16,
) -> Result<(), String> {
    let mut result: Result<(), String> = Err(tr!("err.neverTried"));
    for attempt in 1..=NETWORK_MAX_ATTEMPTS {
        result = match tokio::time::timeout(
            NETWORK_TIMEOUT,
            start_network_node_impl(app.clone(), app.state::<AppState>(), mode.clone(), short_code.clone(), local_port),
        ).await {
            Ok(inner_result) => inner_result,
            Err(_) => Err(tr!("err.networkTimeout", seconds = NETWORK_TIMEOUT.as_secs(), attempt = attempt, max = NETWORK_MAX_ATTEMPTS)),
        };
        if result.is_ok() { break; }
        log_to_file(&app, &format!("[start_network_node] Tentativa {}/{} falhou: {:?}", attempt, NETWORK_MAX_ATTEMPTS, result));
        // Conflito de papel não se resolve tentando de novo (e o nó ativo é de
        // OUTRO papel, legítimo) — falha imediata, sem retry e sem limpeza.
        let active_now = app.state::<AppState>().active_network_mode.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if network_role_conflict(active_now.as_deref(), &mode) {
            return result;
        }
        // Recusa definitiva da API (limite de pedidos, sem permissao, servidor inexistente):
        // repetir so gasta o limite de pedidos por minuto e piora o problema.
        if result.as_ref().err().map(|e| is_permanent_api_error(e)).unwrap_or(false) {
            break;
        }
        if attempt < NETWORK_MAX_ATTEMPTS {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    if result.is_err() {
        // Todas as tentativas falharam: start_network_node_impl grava
        // active_network_mode (e a ConnectionSession) ANTES dos passos que podem
        // falhar/estourar o timeout — sem esta limpeza o estado ficava preso em
        // "host" e entrar como convidado dava "conflito de papel" sem nada rodando.
        // Idempotente: também revoga a sessão órfã na API e mata um sidecar
        // eventualmente já iniciado por uma tentativa cancelada por timeout.
        let state = app.state::<AppState>();
        let _ = stop_network_node_internal(&app, &state).await;
    }
    result
}

/// Erros da API que não mudam tentando de novo na hora.
fn is_permanent_api_error(msg: &str) -> bool {
    ["[RATE_LIMITED]", "[FORBIDDEN]", "[SERVER_NOT_FOUND]", "[VALIDATION_ERROR]", "[BAD_REQUEST]"].iter().any(|c| msg.contains(c))
}

/// `true` quando já existe um nó de rede ativo de um papel DIFERENTE do pedido
/// (host × guest) — nesse caso a troca é recusada e o nó ativo não pode ser
/// tocado. Sem nó ativo, ou com o mesmo papel, não há conflito.
fn network_role_conflict(active_mode: Option<&str>, requested: &str) -> bool {
    matches!(active_mode, Some(active) if active != requested)
}

#[tauri::command]
async fn start_network_node(
    app: tauri::AppHandle,
    mode: String,
    short_code: String,
    local_port: u16,
) -> Result<(), String> {
    start_network_node_with_retry(app, mode, short_code, local_port).await
}

/// Entrega o token atual da conta, que a API usa para confirmar o Cubicase Plus e ligar a sessão ao perfil.
/// O token fica só em memória.
#[tauri::command]
fn set_account_token(access_token: Option<String>) {
    account_auth::set(access_token);
}

/// Opt-in de desenvolvimento: procura um `network_session.json` local (cwd,
/// pasta pai, pasta do executável ou AppData — cobre tanto `tauri dev` quanto
/// produção) e só retorna algo se `provider` for exatamente "mock". Qualquer
/// outro valor (incluindo um "tailscale" antigo) é ignorado — não existe mais
/// fallback silencioso de credenciais reais via arquivo (ver CLAUDE.md).
fn load_local_mock_session(app: &tauri::AppHandle) -> Option<NetworkSession> {
    let file_name = "network_session.json";
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();

    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(file_name));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join(file_name));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join(file_name));
        }
    }
    if let Ok(data_dir) = app.path().app_local_data_dir() {
        candidates.push(data_dir.join(file_name));
    }

    for path in &candidates {
        if let Ok(content) = std::fs::read_to_string(path) {
            if let Ok(session) = serde_json::from_str::<NetworkSession>(&content) {
                if session.provider == "mock" {
                    return Some(session);
                }
            }
        }
    }
    None
}

/// Aguarda (com timeout) o processo do PID informado sair de fato do SO —
/// `CommandChild::kill()` (tauri-plugin-shell) só envia o sinal de encerramento
/// e retorna na hora, sem garantir que o processo (e os sockets que ele tinha
/// aberto, como a porta local do proxy do sidecar) já foi liberado.
async fn wait_for_process_exit(pid: u32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    let sys_pid = Pid::from_u32(pid);
    let mut sys = System::new();
    loop {
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[sys_pid]), true);
        if sys.process(sys_pid).is_none() {
            return;
        }
        if std::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn stop_network_node_internal(
    app: &tauri::AppHandle,
    state: &tauri::State<'_, AppState>,
) -> Result<(), String> {
    log_to_file(app, "=== PARANDO NÓ DE REDE ===");
    // O cleanup abaixo apaga a sala de sinalização na API; o sidecar, ainda vivo por alguns instantes, vê a
    // conexão cair e avisa "signal_lost". Isso é consequência do próprio "parar", não um problema: marca o
    // pedido de parada JÁ AQUI para o leitor do sidecar não transformar esse aviso em notificação ao usuário.
    // Só marca se há um sidecar — é o evento Terminated dele que limpa a marca.
    if state.sidecar_process.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        state.network_stop_requested.store(true, Ordering::SeqCst);
    }
    *state.active_network_mode.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.network_ip.lock().unwrap_or_else(|e| e.into_inner()) = None;

    // 1. Tratar limpeza do provedor simulado Mock
    // IMPORTANTE: O MutexGuard não é `Send` e não pode ser mantido vivo
    // durante um `.await`. Por isso, extraímos o valor e liberamos o lock
    // dentro de um bloco de escopo `{ }` antes de qualquer ponto de suspensão.
    let was_mock_active = {
        let mut mock_active = state.is_mock_active.lock().unwrap_or_else(|e| e.into_inner());
        let was_active = *mock_active;
        *mock_active = false; // Desativa o mock e libera o guard ao sair do bloco
        was_active
    };

    if was_mock_active {
        let _ = app.emit("network-log", NetworkLogPayload {
            message: tr!("net.mock.stopping"),
            is_error: false,
        });
        tokio::time::sleep(Duration::from_millis(200)).await; // Guard já foi liberado, seguro!
        let _ = app.emit("network-log", NetworkLogPayload {
            message: tr!("net.mock.stopped"),
            is_error: false,
        });
    }

    // 2. Encerrar a ConnectionSession ativa (se houver): notifica a API central,
    // que apaga a sessão (ver handleDeleteConnectionSession no Worker). Usa
    // `cleanup()` (best-effort, sem validar estado) em vez de `stop()` porque
    // este caminho também roda no início de todo novo `start_network_node` —
    // pode encontrar a sessão em qualquer estado, inclusive ainda conectando.
    let sm_opt = state.active_session_manager.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(sm) = sm_opt {
        sm.cleanup().await;
    }

    // 3. Tratar limpeza do processo do provedor (sidecar)
    // Mesmo padrão: extrair e liberar o guard antes de qualquer operação assíncrona
    let child_to_kill = {
        let mut process = state.sidecar_process.lock().unwrap_or_else(|e| e.into_inner());
        process.take() // Remove o processo do estado e libera o guard
    };
    let had_child = child_to_kill.is_some();
    if let Some(child) = child_to_kill {
        // Marcar ANTES de matar o processo: o handler de CommandEvent::Terminated
        // roda em outra task assíncrona e precisa saber que esta morte foi solicitada.
        state.network_stop_requested.store(true, Ordering::SeqCst);
        let pid = child.pid();
        let _ = child.kill();
        // kill() só *pede* o encerramento e retorna na hora — não espera o processo
        // sair de fato. start_network_node chama stop_network_node_internal e, na
        // sequência, já tenta religar um sidecar novo na mesma porta local: sem
        // esperar aqui, uma reconexão rápida (ou troca host/guest) podia disputar
        // o bind contra uma porta que o processo antigo ainda não tinha liberado.
        wait_for_process_exit(pid, Duration::from_millis(1500)).await;
    }

    // 4. Emitir status offline apenas se havia um processo rodando
    //    (evita resetar isStarting no frontend durante start_network_node)
    if had_child {
        let _ = app.emit("network-status", NetworkStatusPayload {
            status: "offline".to_string(),
            ip: None,
        });
    }

    Ok(())
}

#[tauri::command]
async fn stop_network_node(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    stop_network_node_internal(&app, &state).await
}

/// Localiza a pasta ".minecraft" (dados do launcher oficial) no sistema do
/// convidado. Cada SO tem uma convenção diferente de onde essa pasta fica —
/// não há como perguntar ao usuário sem quebrar o fluxo "um clique".
fn find_minecraft_dir(app: &tauri::AppHandle) -> Option<PathBuf> {
    let dir = if cfg!(target_os = "windows") {
        // %APPDATA%\.minecraft
        app.path().config_dir().ok().map(|p| p.join(".minecraft"))
    } else if cfg!(target_os = "macos") {
        // ~/Library/Application Support/minecraft
        app.path().config_dir().ok().map(|p| p.join("minecraft"))
    } else {
        // ~/.minecraft
        app.path().home_dir().ok().map(|p| p.join(".minecraft"))
    }?;

    if dir.is_dir() { Some(dir) } else { None }
}

/// Adiciona (ou atualiza, se já existir uma entrada com o mesmo endereço) um
/// servidor na lista "Multiplayer" do launcher oficial do Minecraft do
/// convidado, editando diretamente o servers.dat (formato NBT). Isso poupa o
/// jogador de digitar "localhost:<porta>" manualmente toda vez que conecta.
///
/// É melhor-esforço: se a pasta .minecraft não existir (launcher não
/// instalado, ou instalado por outro launcher que não segue a convenção
/// padrão), retorna "not_found" em vez de erro — o convidado ainda pode
/// digitar o endereço manualmente.
#[tauri::command]
fn add_minecraft_server_entry(app: tauri::AppHandle, name: String, address: String) -> Result<String, String> {
    let dir = match find_minecraft_dir(&app) {
        Some(d) => d,
        None => return Ok("not_found".to_string()),
    };
    let path = dir.join("servers.dat");

    let mut blob = if path.exists() {
        let bytes = std::fs::read(&path).map_err(|e| tr!("err.serversDatRead", error = e))?;
        // Arquivo vazio: lista nova. Arquivo com conteúdo que não conseguimos ler: NÃO sobrescreve — antes
        // era tratado como vazio e a lista de servidores do jogador era apagada e trocada só pela nossa.
        if bytes.is_empty() {
            nbt::Blob::new()
        } else {
            nbt::Blob::from_reader(&mut &bytes[..]).map_err(|_| tr!("err.serversDatUnreadable"))?
        }
    } else {
        nbt::Blob::new()
    };

    let mut servers: Vec<nbt::Value> = match blob.get("servers") {
        Some(nbt::Value::List(list)) => list.clone(),
        _ => Vec::new(),
    };

    // Remove qualquer entrada existente com o mesmo endereço para não duplicar
    // a cada reconexão (o nome do servidor pode ter mudado nesse meio tempo).
    servers.retain(|v| {
        if let nbt::Value::Compound(map) = v {
            !matches!(map.get("ip"), Some(nbt::Value::String(existing_ip)) if existing_ip == &address)
        } else {
            true
        }
    });

    let mut entry: nbt::Map<String, nbt::Value> = nbt::Map::new();
    entry.insert("name".to_string(), nbt::Value::String(name));
    entry.insert("ip".to_string(), nbt::Value::String(address));
    servers.insert(0, nbt::Value::Compound(entry));

    blob.insert("servers", nbt::Value::List(servers))
        .map_err(|e| tr!("err.serversDatBuild", error = e))?;

    let mut out: Vec<u8> = Vec::new();
    blob.to_writer(&mut out).map_err(|e| tr!("err.serversDatSerialize", error = e))?;
    // Cópia do arquivo atual antes de mexer (o jogo só mantém o servers.dat_old dele mesmo) e escrita atômica:
    // uma queda no meio não deixa a lista do jogador truncada.
    if path.is_file() {
        let _ = std::fs::copy(&path, dir.join("servers.dat.cubicase-bak"));
    }
    atomic_write(&path, &out).map_err(|e| tr!("err.serversDatWrite", error = e))?;

    Ok("added".to_string())
}

/// Lista os IDs de versão (nomes de pasta) já instalados em
/// "<.minecraft>/versions/" no cliente do convidado. Usado para decidir a
/// mensagem exibida ao jogador (versão já instalada vs. o launcher vai
/// baixá-la sozinho ao clicar Play).
#[tauri::command]
fn find_installed_minecraft_versions(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let dir = match find_minecraft_dir(&app) {
        Some(d) => d,
        None => return Ok(Vec::new()),
    };
    let versions_dir = dir.join("versions");
    if !versions_dir.is_dir() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(&versions_dir)
        .map_err(|e| tr!("err.listVersions", error = e))?;
    let mut versions = Vec::new();
    for entry in entries.flatten() {
        if entry.path().is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                versions.push(name.to_string());
            }
        }
    }
    Ok(versions)
}

/// Nomes de arquivo em que o launcher oficial pode guardar seus perfis,
/// dependendo de como foi instalado (distribuição clássica vs. Microsoft
/// Store). Como não há como saber com certeza qual o launcher instalado vai
/// ler, tocamos nos dois que existirem.
const LAUNCHER_PROFILE_FILENAMES: [&str; 2] =
    ["launcher_profiles.json", "launcher_profiles_microsoft_store.json"];

/// Garante que exista, no arquivo de perfis do launcher oficial, um perfil
/// apontando para `version_id`, e o marca como selecionado — assim quando o
/// convidado abre o launcher, o perfil certo já está escolhido no dropdown,
/// faltando só clicar em Play (o próprio launcher baixa a versão sozinha se
/// ainda não estiver instalada).
///
/// `game_dir`, quando informado, isola mods/config/saves desse perfil numa
/// pasta própria (fora do `.minecraft/mods` compartilhado) — mesmo modelo do
/// CurseForge: `versions/`/`libraries/` continuam compartilhados dentro do
/// `.minecraft` real (baixados uma vez, reaproveitados por qualquer servidor
/// que use a mesma versão/loader), só o conteúdo específico de cada
/// modpack/servidor fica isolado. Sem isso, dois servidores Forge/Fabric
/// diferentes acabariam misturando mods na mesma pasta compartilhada.
///
/// Edição deliberadamente mínima: parseamos como JSON genérico e só tocamos
/// nos campos que precisamos, preservando todo o resto do arquivo intacto
/// (o schema atual do launcher não é totalmente documentado). Backup em
/// ".bak" antes da primeira escrita.
#[tauri::command]
fn prepare_launcher_profile(
    app: tauri::AppHandle,
    version_id: String,
    profile_name: String,
    game_dir: Option<String>,
) -> Result<String, String> {
    let dir = match find_minecraft_dir(&app) {
        Some(d) => d,
        None => return Ok("not_found".to_string()),
    };

    if let Some(ref gd) = game_dir {
        std::fs::create_dir_all(std::path::Path::new(gd).join("mods"))
            .map_err(|e| tr!("err.instanceDir", error = e))?;
    }

    let mut touched_any = false;

    for filename in LAUNCHER_PROFILE_FILENAMES {
        let path = dir.join(filename);
        if !path.is_file() {
            continue;
        }
        touched_any = true;

        let bytes = std::fs::read(&path).map_err(|e| tr!("err.fileRead", file = filename, error = e))?;
        let mut root: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| tr!("err.fileParse", file = filename, error = e))?;

        let backup_path = dir.join(format!("{}.bak", filename));
        if !backup_path.exists() {
            std::fs::write(&backup_path, &bytes)
                .map_err(|e| tr!("err.fileBackup", file = filename, error = e))?;
        }

        let profiles = root
            .get_mut("profiles")
            .and_then(|p| p.as_object_mut())
            .ok_or_else(|| tr!("err.profilesInvalid", file = filename))?;

        let existing_key = profiles.iter().find_map(|(key, value)| {
            if value.get("lastVersionId").and_then(|v| v.as_str()) == Some(version_id.as_str()) {
                Some(key.clone())
            } else {
                None
            }
        });

        let profile_key = match existing_key {
            Some(key) => key,
            None => {
                let key = uuid::Uuid::new_v4().to_string();
                let now = chrono::Utc::now().to_rfc3339();
                profiles.insert(key.clone(), serde_json::json!({
                    "name": profile_name,
                    "type": "custom",
                    "created": now,
                    "lastUsed": now,
                    "lastVersionId": version_id,
                    "icon": serde_json::Value::Null,
                }));
                key
            }
        };

        // Preenche/atualiza name+gameDir mesmo num perfil que já existia (ex: criado
        // pelo próprio instalador do Forge, que não seta gameDir sozinho) — é assim
        // que a isolação por servidor se aplica também a perfis que não criamos do zero.
        if let Some(profile) = profiles.get_mut(&profile_key) {
            profile["name"] = serde_json::Value::String(profile_name.clone());
            if let Some(ref gd) = game_dir {
                profile["gameDir"] = serde_json::Value::String(gd.clone());
            }
        }

        // Só ajusta o campo de perfil selecionado se ele já existir no
        // arquivo original — não inventamos estrutura de schema desconhecida.
        if root.get("selectedProfile").is_some() {
            root["selectedProfile"] = serde_json::Value::String(profile_key);
        }

        let out = serde_json::to_vec_pretty(&root)
            .map_err(|e| tr!("err.fileSerialize", file = filename, error = e))?;
        atomic_write(&path, &out).map_err(|e| tr!("err.fileWrite", file = filename, error = e))?;
    }

    if !touched_any {
        return Ok("not_found".to_string());
    }
    Ok("ok".to_string())
}

/// Abre o Minecraft Launcher oficial instalado no sistema do convidado.
/// Melhor-esforço: se não conseguir, o jogador ainda pode abrir manualmente
/// (o servidor já está na lista de Multiplayer graças a add_minecraft_server_entry).
#[tauri::command]
fn open_minecraft_launcher() -> Result<(), String> {
    if cfg!(target_os = "windows") {
        // Instalação "clássica" (instalador baixado em minecraft.net, fora da
        // Store): um .exe comum num caminho previsível, checável em disco.
        // Preferimos isso a "shell:AppsFolder" abaixo porque explorer.exe NÃO
        // retorna erro quando o App ID informado não existe — ele simplesmente
        // abre uma janela qualquer do Explorer (tipicamente a pasta Documentos),
        // dando a falsa impressão de que o launcher abriu quando na verdade
        // só existe a instalação clássica, sem o pacote MSIX/Store.
        let classic_launcher = ["ProgramFiles(x86)", "ProgramFiles", "ProgramW6432"]
            .iter()
            .filter_map(|var| std::env::var(var).ok())
            .map(|base| PathBuf::from(base).join("Minecraft Launcher").join("MinecraftLauncher.exe"))
            .find(|path| path.is_file());

        if let Some(exe) = classic_launcher {
            std::process::Command::new(&exe)
                .spawn()
                .map_err(|e| tr!("err.openLauncher", error = e))?;
            return Ok(());
        }

        // Sem instalação clássica encontrada: ativa o app via seu Package Family
        // Name + App ID (mecanismo padrão do Windows para abrir apps MSIX/
        // Microsoft Store por linha de comando — "shell:AppsFolder\<PFN>!<AppId>").
        // O App ID é "!Minecraft", não "!App" (confirmado via `Get-StartApps`;
        // "!App" é um ID genérico que não existe nesse pacote, e por isso
        // explorer.exe caía no comportamento de abrir uma pasta qualquer em vez
        // de sinalizar erro).
        std::process::Command::new("explorer.exe")
            .arg("shell:AppsFolder\\Microsoft.4297127D64EC6_8wekyb3d8bbwe!Minecraft")
            .spawn()
            .map_err(|e| tr!("err.openLauncher", error = e))?;
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
            .args(["-a", "Minecraft"])
            .spawn()
            .map_err(|e| tr!("err.openLauncher", error = e))?;
    } else {
        std::process::Command::new("flatpak")
            .args(["run", "com.mojang.Minecraft"])
            .spawn()
            .map_err(|e| tr!("err.openLauncher", error = e))?;
    }
    Ok(())
}

// ============================================================
// Comandos de Gerenciamento do Servidor Minecraft
// ============================================================

/// Domínios (e subdomínios) de onde o app baixa servidor, Java, instaladores e mods. Qualquer outro host é
/// recusado: a URL pode vir de um pacote ou de uma lista de mods de terceiros.
const ALLOWED_DOWNLOAD_DOMAINS: &[&str] = &[
    "mojang.com", "mojang.net", "minecraft.net", "papermc.io", "fabricmc.net", "minecraftforge.net",
    "neoforged.net", "adoptium.net", "github.com", "githubusercontent.com", "modrinth.com",
    "forgecdn.net", "curseforge.com", "gitlab.com",
];

fn is_allowed_download_origin(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let host = host.to_ascii_lowercase();
    ALLOWED_DOWNLOAD_DOMAINS.iter().any(|d| host == *d || host.ends_with(&format!(".{}", d)))
}

/// Caminho de destino que o frontend pode pedir: absoluto e sem ".." (nunca relativo ao diretório de trabalho).
fn is_plain_absolute_path(p: &std::path::Path) -> bool {
    p.is_absolute() && !p.components().any(|c| matches!(c, std::path::Component::ParentDir))
}

fn validate_download_request(url: &str, dest_path: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "URL de download inválida.".to_string())?;
    if !is_allowed_download_origin(&parsed) {
        return Err(format!("Origem de download não permitida: {}", parsed.host_str().unwrap_or("?")));
    }
    if !is_plain_absolute_path(std::path::Path::new(dest_path)) {
        return Err("Destino de download inválido.".to_string());
    }
    Ok(())
}

/// Teto de um download feito por `download_server_jar` (Java ~200 MB, mods e instaladores bem menos).
const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Baixa um arquivo diretamente via reqwest em Rust (sem PowerShell). Vai em streaming para um `.part` ao
/// lado do destino — nada fica inteiro na memória — e só vira o arquivo final depois que o tamanho e o
/// checksum conferem; uma falha nunca deixa um arquivo truncado no destino.
#[tauri::command]
async fn download_server_jar(url: String, dest_path: String, expected_sha1: Option<String>, expected_sha256: Option<String>) -> Result<(), String> {
    validate_download_request(&url, &dest_path)?;

    // Cria o diretório de destino se necessário (ex: pasta "mods"/"plugins" de um
    // servidor recém-criado, que só existe fisicamente quando o primeiro arquivo é
    // adicionado). A raiz do servidor já existe nos usos originais (server.jar/builds
    // do Paper), então isso é um no-op nesses casos.
    if let Some(parent) = std::path::Path::new(&dest_path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let part_path = format!("{}.part", dest_path);

    const MAX_ATTEMPTS: u32 = 3;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(900)) // arquivos grandes em link lento
        // Um redirecionamento também só pode ir para uma origem permitida.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 10 && is_allowed_download_origin(attempt.url()) { attempt.follow() } else { attempt.stop() }
        }))
        .build()
        .map_err(|e| e.to_string())?;

    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let result: Result<(), String> = async {
            let mut response = client.get(&url).send().await.map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(tr!("err.downloadHttp", status = response.status()));
            }
            if response.content_length().map_or(false, |n| n > MAX_DOWNLOAD_BYTES) {
                return Err("Arquivo grande demais para baixar.".to_string());
            }

            // Verificar integridade contra o checksum esperado (SHA1 para o manifest da
            // Mojang, SHA256 para builds do PaperMC e Adoptium). Sem isso, um download
            // truncado/corrompido só era percebido bem depois, quando o servidor
            // falhava ao iniciar com um erro genérico e opaco.
            use sha2::Digest;
            let mut sha1 = sha1_smol::Sha1::new();
            let mut sha256 = sha2::Sha256::new();
            let mut total: u64 = 0;
            {
                let mut file = File::create(&part_path).map_err(|e| e.to_string())?;
                while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                    total += chunk.len() as u64;
                    if total > MAX_DOWNLOAD_BYTES {
                        return Err("Arquivo grande demais para baixar.".to_string());
                    }
                    sha1.update(&chunk);
                    sha256.update(&chunk);
                    file.write_all(&chunk).map_err(|e| e.to_string())?;
                }
                file.flush().map_err(|e| e.to_string())?;
            }

            if let Some(expected) = &expected_sha1 {
                let actual = sha1.digest().to_string();
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(tr!("err.checksumSha1", expected = expected, actual = actual));
                }
            }
            if let Some(expected) = &expected_sha256 {
                let actual = format!("{:x}", sha256.finalize());
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(tr!("err.checksumSha256", expected = expected, actual = actual));
                }
            }

            std::fs::rename(&part_path, &dest_path).map_err(|e| e.to_string())?;
            Ok(())
        }.await;

        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Não deixar um arquivo truncado/corrompido no disco entre tentativas.
                let _ = std::fs::remove_file(&part_path);
                last_err = e;
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt - 1))).await;
                }
            }
        }
    }

    Err(tr!("err.downloadAttempts", attempts = MAX_ATTEMPTS, error = last_err))
}

/// O Java que o Cubicase executa vive sempre em `<dados do app>/runtime/<java-N>/bin/java(.exe)` (baixado
/// por ele). Qualquer outro executável é recusado: o caminho vem do frontend.
fn is_app_java_path(p: &std::path::Path) -> bool {
    let name_ok = p.file_name().and_then(|n| n.to_str()).map_or(false, |n| {
        n.eq_ignore_ascii_case("java.exe") || n.eq_ignore_ascii_case("javaw.exe") || n == "java"
    });
    let bin_ok = p.parent().and_then(|d| d.file_name()).map_or(false, |n| n.eq_ignore_ascii_case("bin"));
    let runtime_ok = p
        .parent()
        .and_then(|bin| bin.parent())
        .and_then(|jre| jre.parent())
        .and_then(|rt| rt.file_name())
        .map_or(false, |n| n.eq_ignore_ascii_case("runtime"));
    is_plain_absolute_path(p) && name_ok && bin_ok && runtime_ok
}

fn check_app_java_path(java_path: &str) -> Result<(), String> {
    if is_app_java_path(std::path::Path::new(java_path)) {
        Ok(())
    } else {
        Err(tr!("err.javaPathInvalid"))
    }
}

/// Limites da extração do Java (um JDK tem na casa de 500 entradas e ~400 MB descompactado).
const MAX_JRE_ZIP_ENTRIES: usize = 20_000;
const MAX_JRE_UNPACKED_BYTES: u64 = 3 * 1024 * 1024 * 1024;

/// `extract_jre_zip` apaga o destino: só aceita `<...>/runtime/<pasta>`, absoluto e sem "..".
fn is_jre_extract_target(p: &std::path::Path) -> bool {
    is_plain_absolute_path(p)
        && p.parent().and_then(|d| d.file_name()).map_or(false, |n| n.eq_ignore_ascii_case("runtime"))
        && p.file_name().is_some()
}

/// Extrai o zip da JRE (baixado via `download_server_jar`, já com verificação de
/// SHA256) para `extract_path`, usando `enclosed_name()` para bloquear zip-slip
/// — mesma defesa já usada em `extract_modpack_overrides` — e substitui o antigo
/// fluxo em PowerShell (Expand-Archive + Move-Item), que não validava os caminhos
/// dentro do zip. Depois achata a estrutura: os pacotes da Adoptium sempre
/// empacotam o JDK dentro de uma única pasta-raiz (ex.: "jdk-21.0.12+9/"), e o
/// resto do app espera `bin/java.exe` direto em `extract_path`.
#[tauri::command]
async fn extract_jre_zip(zip_path: String, extract_path: String) -> Result<(), String> {
    let extract_root = PathBuf::from(&extract_path);
    // O destino é apagado antes de extrair: só pode ser uma pasta de runtime do app (".../runtime/<java-N>").
    if !is_jre_extract_target(&extract_root) || !is_plain_absolute_path(std::path::Path::new(&zip_path)) {
        return Err("Destino da extração inválido.".to_string());
    }
    if extract_root.exists() {
        std::fs::remove_dir_all(&extract_root).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(&extract_root).map_err(|e| e.to_string())?;

    let result: Result<(), String> = (|| {
        let file = File::open(&zip_path).map_err(|e| tr!("err.openFile", error = e))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| tr!("err.invalidArchive", error = e))?;
        if archive.len() > MAX_JRE_ZIP_ENTRIES {
            return Err(tr!("err.invalidArchive", error = "entradas demais"));
        }

        let mut extracted_total: u64 = 0;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            extracted_total = extracted_total.saturating_add(entry.size());
            if extracted_total > MAX_JRE_UNPACKED_BYTES {
                return Err(tr!("err.invalidArchive", error = "conteúdo grande demais"));
            }
            let enclosed = match entry.enclosed_name() {
                Some(p) => p,
                None => continue,
            };
            let out_path = extract_root.join(&enclosed);
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
            } else {
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut out_file = File::create(&out_path).map_err(|e| e.to_string())?;
                std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
            }
        }

        // Achata a pasta-raiz única do zip (ex.: "jdk-21.0.12+9/") movendo seu
        // conteúdo para extract_root, replicando o que o script PowerShell antigo fazia.
        let entries: Vec<_> = std::fs::read_dir(&extract_root)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .collect();
        if entries.len() == 1 && entries[0].path().is_dir() {
            let subfolder = entries[0].path();
            for child in std::fs::read_dir(&subfolder).map_err(|e| e.to_string())? {
                let child = child.map_err(|e| e.to_string())?;
                let dest = extract_root.join(child.file_name());
                std::fs::rename(child.path(), dest).map_err(|e| e.to_string())?;
            }
            std::fs::remove_dir_all(&subfolder).map_err(|e| e.to_string())?;
        }

        Ok(())
    })();

    let _ = std::fs::remove_file(&zip_path);

    if result.is_err() {
        let _ = std::fs::remove_dir_all(&extract_root);
    }

    result
}

/// Calcula o SHA1 de um arquivo local qualquer — usado pelo front-end na
/// sincronização de mods do convidado, pra comparar o que já existe na
/// instância isolada local contra o que o host diz que o servidor precisa
/// (ver resolve_server_mods/GET "/mods", do lado do host, e src/lib/modSync.ts
/// do lado do convidado).
#[tauri::command]
async fn compute_file_sha1(path: String) -> Result<String, String> {
    sha1_of_file(std::path::Path::new(&path))
}

/// Equivalente local de "GET /mods" (ver handle_mods_list) — usado quando o
/// próprio host quer jogar no seu servidor (fluxo "Jogar" na aba Convidado
/// para "Meus Servidores"): resolve a lista de mods direto da pasta do
/// servidor no disco, sem passar pela mesh (o host não conecta na própria
/// rede). `resolve_server_mods` faz IO bloqueante + uma chamada de rede
/// síncrona (via runtime Tokio próprio) — roda numa thread dedicada do pool
/// de blocking pra não travar o runtime async dos outros comandos Tauri.
#[tauri::command]
async fn list_local_server_mods(server_dir: String) -> Result<Vec<ModManifestEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || resolve_server_mods(std::path::Path::new(&server_dir)))
        .await
        .map_err(|e| e.to_string())?
}

/// Copia um mod direto da pasta mods/ do servidor local pra instância
/// isolada do cliente (mesmo papel de `download_mod_file`, mas sem rede —
/// usado pelo fluxo "Jogar" do próprio host, ver `list_local_server_mods`).
#[tauri::command]
async fn copy_local_mod_file(from_path: String, to_path: String) -> Result<(), String> {
    // Só copia um .jar existente para um destino .jar absoluto e sem "..": não serve para sobrescrever
    // qualquer arquivo do computador.
    let is_jar = |p: &str| std::path::Path::new(p).extension().map_or(false, |e| e.eq_ignore_ascii_case("jar"));
    // A origem também pode ser um mod só de cliente guardado como `.jar.disabled` no servidor.
    let from_is_jar = is_jar(&from_path) || from_path.to_lowercase().ends_with(".jar.disabled");
    // Textura/shader do conteúdo do convidado (.zip em resourcepacks/shaderpacks, de e para): o host jogando no próprio servidor.
    let content_zip = is_guest_content_zip(std::path::Path::new(&from_path)) && is_guest_content_zip(std::path::Path::new(&to_path));
    if !content_zip && (!from_is_jar || !is_jar(&to_path))
        || !is_plain_absolute_path(std::path::Path::new(&from_path))
        || !is_plain_absolute_path(std::path::Path::new(&to_path))
        || !std::path::Path::new(&from_path).is_file()
    {
        return Err(tr!("err.modCopyInvalid"));
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = std::path::Path::new(&to_path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&from_path, &to_path).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Origens de onde um mod pode ser baixado: o CDN do Modrinth (HTTPS), o proxy local do sidecar que leva
/// ao host pelo P2P (loopback:25568) ou, no plano B, o servidor de mods do host na rede do Radmin
/// (IP 26.x.x.x, porta 25567).
fn is_allowed_mod_origin(url: &reqwest::Url) -> bool {
    match url.scheme() {
        "https" => url.host_str() == Some("cdn.modrinth.com") && url.port().is_none(),
        "http" => {
            (url.host_str() == Some("127.0.0.1") && url.port() == Some(25568))
                || (url.host_str().map_or(false, radmin::is_radmin_ip) && url.port() == Some(25567))
        }
        _ => false,
    }
}

/// Valida URL e destino de download_mod_file. O destino só pode ser um arquivo
/// `.jar` sem componentes ".." (impede largar arquivos fora da pasta de mods).
fn validate_mod_download(url: &str, dest_path: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "URL de download inválida.".to_string())?;
    if !is_allowed_mod_origin(&parsed) {
        return Err(format!("Origem de download não permitida: {}", parsed.host_str().unwrap_or("?")));
    }
    let dest = std::path::Path::new(dest_path);
    if dest.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("Destino de download inválido.".to_string());
    }
    let ok_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_lowercase().ends_with(".jar"))
        .unwrap_or(false);
    // Texturas e shaders do conteúdo do convidado são .zip, e só podem cair na pasta própria deles.
    if !ok_name && !is_guest_content_zip(dest) {
        return Err("Destino de download inválido (esperado um arquivo .jar).".to_string());
    }
    Ok(())
}

/// `.../resourcepacks/x.zip` ou `.../shaderpacks/x.zip`: o único .zip que a lista de conteúdo do host pode gravar.
fn is_guest_content_zip(path: &std::path::Path) -> bool {
    let zip = path.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.to_lowercase().ends_with(".zip"));
    let folder = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    zip && (folder.eq_ignore_ascii_case("resourcepacks") || folder.eq_ignore_ascii_case("shaderpacks"))
}

/// Baixa um mod (do CDN do Modrinth ou direto do host pela mesh, via a rota
/// "/mods/file" — para quem chama, é só uma URL HTTP) em streaming pro disco
/// (nunca carrega o arquivo inteiro em memória, diferente de
/// `download_server_jar`, pensado pra arquivos menores) e, em caso de falha
/// no meio (link da mesh instável, por exemplo), RETOMA de onde parou via
/// "Range: bytes=<já escrito>-" em vez de reiniciar do zero — importante
/// porque mods individuais de um modpack grande podem passar de 50-100MB, e
/// reiniciar repetidamente do zero sobre um link instável faria o progresso
/// nunca avançar. O arquivo parcial só é descartado se o SHA1 final não
/// bater (corrupção) ou depois de esgotar todas as tentativas.
#[tauri::command]
async fn download_mod_file(url: String, dest_path: String, expected_sha1: Option<String>) -> Result<(), String> {
    use futures_util::StreamExt;

    // A lista de mods vem de terceiros (o host de um servidor, um pacote
    // .cubicase): só aceita destinos .jar sem "..", e origens conhecidas.
    validate_mod_download(&url, &dest_path)?;

    if let Some(parent) = std::path::Path::new(&dest_path).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    const MAX_ATTEMPTS: u32 = 5;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600)) // mod individual, mas a mesh pode ser lenta
        // Redirecionamento só para origens também permitidas (senão um CDN
        // comprometido/URL forjada escapava da allowlist por um 302).
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if is_allowed_mod_origin(attempt.url()) { attempt.follow() } else { attempt.stop() }
        }))
        .build()
        .map_err(|e| e.to_string())?;

    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let already_written: u64 = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);

        let mut req = client.get(&url);
        if already_written > 0 {
            req = req.header("Range", format!("bytes={}-", already_written));
        }

        let attempt_result: Result<(), String> = async {
            let response = req.send().await.map_err(|e| e.to_string())?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            // 206 = o servidor aceitou retomar do byte que já tínhamos; qualquer
            // outro 2xx (normalmente 200) significa que ele mandou o arquivo
            // inteiro de novo desde o início — nesse caso o arquivo local
            // precisa ser recriado do zero, não apendado.
            let resumed = status.as_u16() == 206;

            let mut file = if resumed {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&dest_path)
                    .map_err(|e| e.to_string())?
            } else {
                File::create(&dest_path).map_err(|e| e.to_string())?
            };

            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| e.to_string())?;
                file.write_all(&chunk).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        .await;

        match attempt_result {
            Ok(()) => {
                let verified = match &expected_sha1 {
                    Some(expected) => sha1_of_file(std::path::Path::new(&dest_path))
                        .map(|actual| actual.eq_ignore_ascii_case(expected))
                        .unwrap_or(false),
                    None => true,
                };
                if verified {
                    return Ok(());
                }
                // Hash não bateu: o arquivo pode estar corrompido em qualquer
                // ponto (não só no fim), então descarta tudo e recomeça do
                // zero na próxima tentativa — diferente de uma falha de rede
                // no meio, onde o que já foi escrito continua confiável.
                let _ = std::fs::remove_file(&dest_path);
                last_err = tr!("err.checksumSha1AfterDownload");
            }
            Err(e) => {
                last_err = e;
                // Não apaga o arquivo parcial aqui — é exatamente o que permite
                // retomar via Range na próxima tentativa em vez de reiniciar.
            }
        }

        if attempt < MAX_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(500 * 2u64.pow((attempt - 1).min(6)))).await;
        }
    }

    let _ = std::fs::remove_file(&dest_path);
    Err(tr!("err.modDownloadAttempts", attempts = MAX_ATTEMPTS, error = last_err))
}

#[derive(Serialize, Clone)]
struct DiagnosticPayload {
    level: String, // "info" | "warning" | "error" | "critical"
    title: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    // Código estável (ex: "java_version_incompatible") para o frontend reagir
    // programaticamente (ex: disparar uma auto-correção) sem parsear o título/mensagem
    // em português, que pode mudar de texto sem aviso.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    // Texto bruto do crash-report novo (ou, na ausência dele, a cauda de
    // logs/latest.log) para o analisador de causas do frontend (crashAnalyzer.ts)
    // examinar padrões que uma única linha de stdout não revela (ex: conflito de mod).
    #[serde(rename = "crashReportText", skip_serializing_if = "Option::is_none")]
    crash_report_text: Option<String>,
    #[serde(rename = "crashReportFile", skip_serializing_if = "Option::is_none")]
    crash_report_file: Option<String>,
    // Retrato de RAM/CPU do sistema pouco antes do crash (última amostra da
    // thread de monitoramento de recursos) + quanto foi alocado (-Xmx) para o
    // servidor — permite ao frontend (resourceDiagnostics.ts) diferenciar
    // "aumente a RAM alocada" de "seu computador não tem RAM suficiente".
    #[serde(rename = "resourceSnapshot", skip_serializing_if = "Option::is_none")]
    resource_snapshot: Option<ResourceSample>,
    #[serde(rename = "allocatedRamMb", skip_serializing_if = "Option::is_none")]
    allocated_ram_mb: Option<u64>,
}

/// Remove sequências de escape ANSI (CSI `ESC [ ... <letra>` e OSC `ESC ] ... BEL/ESC`)
/// de uma linha lida do processo Minecraft. Rodar o Java sob um pseudo-terminal
/// (ver start_minecraft_server) faz processos que decidiam sozinhos, via
/// detecção de terminal, se coloriam a saída, passarem a emitir códigos de cor
/// mesmo aqui — sem isso, o console mostraria caracteres de controle brutos
/// misturados no meio das mensagens. Não tenta ser um parser completo de
/// VT100, só cobre os casos práticos de saída de console (cores, cursor).
fn strip_ansi_codes(input: &str) -> String {
    if !input.contains('\u{1b}') {
        return input.to_string(); // caminho comum: nada a remover
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2 == '\u{7}' || c2 == '\u{1b}' {
                        break;
                    }
                }
            }
            _ => {} // ESC solto — descarta só ele
        }
    }
    out
}

/// Remove um prompt "> " solto no início de uma linha.
///
/// O Forge usa o JLine pro console, que — ao detectar que está conectado a
/// um terminal de verdade (nosso pseudo-terminal, ver start_minecraft_server)
/// em vez de um pipe simples — imprime um prompt "> " antes de esperar cada
/// comando, SEM quebra de linha depois. Como não há ninguém "digitando" de
/// verdade pra sobrescrever esse prompt na tela (é tudo injetado
/// programaticamente), ele acaba grudado no início do que vier em seguida no
/// fluxo — o eco do próximo comando, ou até uma linha de log real do
/// servidor. Tentei desativar isso via configuração da JVM (flags de JLine
/// 2.x e 3.x) sem sucesso total; isso aqui trata o sintoma diretamente:
/// remove só os 2 caracteres do prompt, preservando o resto da linha —
/// nunca acontece com Vanilla (log real sempre começa com "[HH:MM:SS]").
fn strip_leading_jline_prompt(line: &str) -> String {
    line.strip_prefix("> ")
        .or_else(|| line.strip_prefix('>'))
        .unwrap_or(line)
        .to_string()
}

/// Reconhece padrões conhecidos de causa de crash em uma linha de stdout/stderr
/// do processo Java e retorna (código, título, mensagem) prontos para exibição
/// ao usuário — e para o frontend decidir se há uma auto-correção aplicável.
/// Retorna `None` se a linha não corresponder a nenhuma causa conhecida — nesse
/// caso o chamador cai no diagnóstico genérico de "crashed".
fn detect_known_mc_error(line: &str) -> Option<(String, String, String)> {
    if line.contains("OutOfMemoryError") || line.contains("Could not reserve enough space") {
        return Some((
            "out_of_memory".to_string(),
            tr!("mc.oom.title"),
            tr!("mc.oom.message"),
        ));
    }
    if line.contains("UnsupportedClassVersionError") {
        return Some((
            "java_version_incompatible".to_string(),
            tr!("mc.javaVersion.title"),
            tr!("mc.javaVersion.message"),
        ));
    }
    if line.contains("Address already in use") || line.contains("BindException") {
        return Some((
            "port_in_use".to_string(),
            tr!("mc.portInUse.title"),
            tr!("mc.portInUse.message"),
        ));
    }
    if line.contains("You need to agree to the EULA") {
        return Some((
            "eula_not_accepted".to_string(),
            tr!("mc.eula.title"),
            tr!("mc.eula.message"),
        ));
    }
    // O Windows barrou a escrita (ex.: "Acesso controlado a pastas" ligado): o Java reclama de acesso negado.
    if line.contains("AccessDeniedException") || line.contains("Access is denied") || line.contains("Acesso negado") {
        return Some((
            "access_denied".to_string(),
            tr!("mc.accessDenied.title"),
            tr!("mc.accessDenied.message"),
        ));
    }
    None
}

/// Testa se dá para gravar em `path` (cria a pasta se preciso e escreve/apaga um arquivo de teste).
/// Devolve "ok", "denied" (o Windows recusou o acesso, caso típico do "Acesso controlado a pastas")
/// ou o texto do erro, para qualquer outro problema. Não confunde "negado" com disco cheio ou caminho inválido.
#[tauri::command]
async fn probe_folder_write(path: String) -> Result<String, String> {
    let dir = PathBuf::from(&path);
    if !dir.is_absolute() || dir.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(tr!("err.javaPathInvalid"));
    }
    Ok(probe_dir_write(&dir))
}

fn probe_dir_write(dir: &std::path::Path) -> String {
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5);
    if let Err(e) = std::fs::create_dir_all(dir) {
        return if denied(&e) { "denied".to_string() } else { e.to_string() };
    }
    let probe = dir.join(format!(".cubicase-teste-{}", std::process::id()));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            "ok".to_string()
        }
        Err(e) if denied(&e) => "denied".to_string(),
        Err(e) => e.to_string(),
    }
}

/// Detecta a linha de log que sinaliza que o servidor Minecraft terminou de
/// inicializar e está pronto para aceitar conexões (ex: "[12:00:00] [Server
/// thread/INFO]: Done (5.432s)! For help, type "help""). Usada tanto pela
/// thread de leitura do PTY quanto pelos testes de lifecycle (ver tests.rs).
fn is_server_ready_line(line: &str) -> bool {
    line.contains("Done (") && line.contains("INFO")
}

/// Resultado da decisão de "por que o processo Java encerrou", combinando os
/// três sinais independentes usados na thread de monitoramento de
/// start_minecraft_server (ver comentário original lá: exit code, se surgiu
/// um crash-report novo, e se a parada foi pedida pelo usuário).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McShutdownOutcome {
    /// Parada normal: comando "stop" salvou o mundo e encerrou (exit code 0),
    /// ou o usuário/app pediu a parada explicitamente — mesmo que isso tenha
    /// exigido um kill forçado depois do timeout de 15s.
    Normal,
    /// Crash: o processo saiu sem ter sido pedido E sem exit code 0, OU
    /// (mesmo com exit code 0 / stop pedido) apareceu um crash-report novo —
    /// este último sempre vence, pois indica que algo deu errado durante a
    /// execução mesmo que o processo tenha conseguido sair "normalmente" depois.
    Crashed,
}

/// Decide se o encerramento do processo Java foi uma parada normal ou um
/// crash. Extraído de start_minecraft_server para poder ser testado sem
/// precisar spawnar um processo de verdade nem um AppHandle.
fn decide_mc_shutdown_outcome(
    exit_code: Option<i32>,
    stop_requested: bool,
    has_new_crash_report: bool,
) -> McShutdownOutcome {
    let exit_code_ok = exit_code == Some(0);
    let is_normal_shutdown = exit_code_ok || stop_requested;
    if is_normal_shutdown && !has_new_crash_report {
        McShutdownOutcome::Normal
    } else {
        McShutdownOutcome::Crashed
    }
}

/// Detecta as mensagens padrão do servidor vanilla/Forge/Fabric/Paper que indicam
/// entrada/saída de um jogador ("X joined the game" / "X left the game") para
/// alimentar o heartbeat da ConnectionSession e a lista de jogadores do painel
/// web, já que o Rust não tem RCON/consulta de estado. O parsing (estrito, contra
/// chat forjado) vive em players.rs.
fn parse_player_event(line: &str) -> Option<(String, bool)> {
    players::parse_player_event(line)
}

/// Trunca uma string em um limite de caracteres (não bytes, para não quebrar
/// UTF-8) — usado para caber o texto de crash-reports/logs no payload do evento.
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{}\n... (truncado)", truncated)
    }
}

/// Lê as últimas `max_lines` linhas de `<server_dir>/logs/latest.log`, usado
/// como fallback do crash-report quando o crash não gerou um (ex: crash nativo
/// da JVM antes do world carregar, ou OOM muito cedo na inicialização).
fn read_log_tail(server_dir: &str, max_lines: usize) -> Option<String> {
    let log_path = std::path::Path::new(server_dir).join("logs").join("latest.log");
    let content = std::fs::read_to_string(&log_path).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join("\n"))
}

/// Reporta o status do processo Minecraft (online/offline/starting/stopping/crashed)
/// pra API Central, pelo shortCode do servidor ativo (`active_short_code`) —
/// independente da rede mesh estar ligada ou não (ver POST .../heartbeat em
/// handleHeartbeat no Worker). Reaproveita a fila de sincronização já existente
/// (SyncOperationType::Heartbeat/execute_heartbeat), que já sabe fazer retry/backoff.
/// Sem shortCode ativo (servidor nunca foi registrado na API Central), não há o
/// que reportar.
fn report_mc_status(app: &tauri::AppHandle, state: &AppState, status: &str) {
    let short_code = state.active_short_code.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(sc) = short_code {
        let (current_players, names) = {
            let online = state.minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner());
            let mut names: Vec<String> = online.iter().cloned().collect();
            names.sort();
            names.truncate(mc_report::MAX_NAMES);
            (online.len() as u32, names)
        };
        let radmin_ip = radmin::cached_ip();
        let port = state.minecraft_port.load(Ordering::SeqCst);
        // Só vai para a central se algo mudou (status, jogadores, porta, IP do Radmin) ou se já é hora do sinal de vida.
        let snapshot = mc_report::Reported { status: status.to_string(), players: current_players, names: names.clone(), port, radmin_ip: radmin_ip.clone() };
        if !mc_report::should_send(&sc, snapshot) {
            return;
        }
        let mut payload = serde_json::json!({
            "shortCode": sc,
            "status": status,
            "currentPlayers": current_players,
            // Nomes de quem está online: a central só guarda se o servidor estiver ligado a um Discord (avisos de entrada/saída).
            "playerNames": names,
            // IP do host na rede do Radmin VPN (null se não está conectado a uma): é o plano B dos convidados.
            "radminIp": radmin_ip,
        });
        if port != 0 {
            payload["port"] = serde_json::json!(port);
        }
        enqueue_operation(app, SyncOperationType::Heartbeat, payload);
    }
}

/// Inicia o servidor Minecraft usando o Java instalado pelo CubeForge.
/// Redireciona stdout/stderr para eventos `minecraft-log`.
/// Usa polling TCP para detectar quando o servidor está realmente pronto
/// para aceitar conexões — independente de mensagens de log específicas.
#[tauri::command]
async fn start_minecraft_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    server_dir: String,
    java_path: String,
    ram_gb: u32,
    local_port: u16,
    server_jar_name: Option<String>,  // "forge-1.20.1-47.1.0-shim.jar" para Forge (versões antigas)
    launch_args_dir: Option<String>,  // "libraries/net/minecraftforge/forge/1.20.1-47.1.0" para Forge/NeoForge modernos (1.17+), sem JAR único
) -> Result<(), String> {
    check_app_java_path(&java_path)?;
    if ram_gb == 0 {
        return Err(tr!("err.javaPathInvalid"));
    }
    let jar_name = server_jar_name.unwrap_or_else(|| "server.jar".to_string());
    // O .jar e a pasta de argumentos vão direto na linha de comando do Java: nome simples / caminho relativo
    // sem "..", e nunca uma opção (começando com "-" ou "@").
    if !is_safe_relative_component(&jar_name) || jar_name.starts_with('-') || jar_name.starts_with('@') {
        return Err(tr!("err.javaPathInvalid"));
    }
    if let Some(dir) = &launch_args_dir {
        let p = std::path::Path::new(dir);
        let bad = dir.is_empty()
            || dir.starts_with('-')
            || dir.starts_with('@')
            || p.is_absolute()
            || p.components().any(|c| !matches!(c, std::path::Component::Normal(_)));
        if bad {
            return Err(tr!("err.javaPathInvalid"));
        }
    }
    log_to_file(&app, &format!(
        "=== INICIANDO SERVIDOR MC (dir={}, porta={}, ram={}GB, jar={}, argsDir={:?}) ===",
        server_dir, local_port, ram_gb, jar_name, launch_args_dir
    ));

    // Uma exportação .cubicase desta pasta em andamento exige o servidor parado
    // até o fim (ver pack.rs) — a trava precisa estar aqui, no backend.
    if pack::export_in_progress_for(&server_dir) {
        return Err(tr!("pack.err.exportingBlocksStart"));
    }
    // Atualização de versão em andamento: o servidor não pode subir no meio da troca de arquivos.
    if upgrade::upgrade_in_progress_for(&server_dir) {
        return Err(tr!("upgrade.err.blocksStart"));
    }
    // Servidor importado de um pacote leve com mods ainda por baixar.
    if pack::has_pending_mods(&server_dir) {
        return Err(tr!("pack.err.pendingBlocksStart"));
    }

    // Parar qualquer servidor que já esteja rodando
    stop_minecraft_server_internal(&app, &state).await;
    report_mc_status(&app, state.inner(), "starting");

    // Construir argumentos do Java
    let mut args = vec![
        format!("-Xms512M"),
        format!("-Xmx{}G", ram_gb),
        // Complementa o "chcp 65001" (ver spawn logo abaixo): garante que a
        // própria JVM decodifica/codifica texto como UTF-8 em vez de herdar
        // a code page ANSI legada do Windows pra essas propriedades. Sem
        // isso, acentos e caracteres especiais em chat/comandos viravam "?"
        // ou ficavam ilegíveis nos dois sentidos sob um pseudo-terminal.
        "-Dfile.encoding=UTF-8".to_string(),
        "-Dsun.jnu.encoding=UTF-8".to_string(),
        "-Dstdin.encoding=UTF-8".to_string(),
        "-Dstdout.encoding=UTF-8".to_string(),
        "-Dstderr.encoding=UTF-8".to_string(),
        // Forge usa JLine pro console — ao rodar sob um pseudo-terminal de
        // verdade (em vez de um pipe simples), o JLine detecta isso e ativa
        // modo "terminal esperto" (eco de entrada, edição de linha), fazendo
        // cada comando enviado aparecer duplicado no console (uma vez pelo
        // nosso próprio eco, outra pelo eco do JLine). O Vanilla usa um
        // leitor mais simples que não faz isso. Essa flag manda o JLine
        // tratar o terminal como "não suportado" (modo simples, sem eco) —
        // mesma recomendação usada por outras ferramentas que encapsulam o
        // console do Minecraft/Forge.
        "-Djline.terminal=jline.UnsupportedTerminal".to_string(),
    ];
    if let Some(args_dir) = &launch_args_dir {
        // Forge/NeoForge 1.17+: não há JAR único, o instalador gera libraries/ + run.bat/run.sh
        // que invocam `java @user_jvm_args.txt @libraries/.../win_args.txt` (ver run.bat/run.sh gerados)
        let args_file_name = if cfg!(target_os = "windows") { "win_args.txt" } else { "unix_args.txt" };
        args.push("@user_jvm_args.txt".to_string());
        args.push(format!("@{}/{}", args_dir, args_file_name));
    } else {
        args.push("-jar".to_string());
        args.push(jar_name.clone());
    }
    args.push("nogui".to_string());

    log_to_file(&app, &format!("Executando: {} {:?}", java_path, args));

    ensure_max_tick_time_disabled(&server_dir);

    // --- Checar porta ocupada ANTES de iniciar o processo ---
    // Lê a porta configurada em server.properties (cai para `local_port` se ausente/ilegível)
    // e testa se algo já está escutando nela. Se estiver, o Java vai falhar ao dar bind
    // (BindException) de qualquer forma — detectar isso antes evita subir o processo à toa
    // e permite uma mensagem de causa específica em vez do "crashed" genérico.
    let server_port = {
        let properties_path = format!("{}/server.properties", server_dir);
        match std::fs::read_to_string(&properties_path) {
            Ok(contents) => {
                let mut port_opt: Option<u16> = None;
                for line in contents.lines() {
                    if let Some(rest) = line.strip_prefix("server-port=") {
                        if let Ok(p) = rest.trim().parse::<u16>() {
                            port_opt = Some(p);
                            break;
                        }
                    }
                }
                port_opt.unwrap_or(local_port)
            }
            Err(_) => local_port,
        }
    };
    state.minecraft_port.store(server_port, Ordering::SeqCst);
    // Retry com backoff: é comum a porta aparecer "ocupada" por um instante logo após
    // parar um servidor anterior (socket ainda em TIME_WAIT) — sem isso, o usuário via
    // um erro de porta ocupada mesmo tendo acabado de clicar em "Parar" um segundo antes.
    // Só falha de verdade se continuar ocupada depois de todas as tentativas.
    const PORT_CHECK_ATTEMPTS: u32 = 4;
    let port_addr = format!("127.0.0.1:{}", server_port);
    if let Ok(parsed_addr) = port_addr.parse() {
        for attempt in 1..=PORT_CHECK_ATTEMPTS {
            if TcpStream::connect_timeout(&parsed_addr, Duration::from_millis(300)).is_err() {
                break; // Nada escutando na porta — livre para iniciar.
            }
            if attempt == PORT_CHECK_ATTEMPTS {
                let msg = tr!("mc.portBusy", port = server_port);
                log_to_file(&app, &format!("[MC] Porta ocupada após {} tentativas, abortando início: {}", PORT_CHECK_ATTEMPTS, msg));
                return Err(msg);
            }
            log_to_file(&app, &format!("[MC] Porta {} ainda ocupada (tentativa {}/{}), aguardando...", server_port, attempt, PORT_CHECK_ATTEMPTS));
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }

    // Iniciar processo Java sob um pseudo-terminal (PTY), não um pipe simples.
    //
    // Por quê: Forge (e potencialmente outros mod loaders) substitui/envolve o
    // System.out do Java pra rotear a saída dos mods pelo log formatado, e esse
    // wrapper faz buffering em bloco em vez de dar flush por linha quando
    // detecta que a saída não está conectada a um terminal de verdade. Durante
    // o boot, a rajada de mensagens é densa o bastante pra encher o buffer
    // sozinha; depois, com mensagens esparsas de jogo (chat, comandos, entrada
    // de jogador), o buffer nunca enche e a saída nunca é descarregada — o
    // console parece "travar" bem depois do "Done (", mesmo com o servidor
    // funcionando normalmente (confirmado: Vanilla não tem esse problema,
    // só servidores com Forge). Um PTY faz o processo achar que está mesmo
    // conectado a um terminal interativo, o que restaura o flush por linha —
    // é a mesma técnica usada por painéis de hospedagem de Minecraft.
    //
    // Diferença prática: um PTY combina stdout+stderr num único fluxo (é
    // assim que um terminal de verdade funciona) — não há mais streams
    // separados, então a thread de leitura abaixo aplica a mesma lógica que
    // antes só rodava pro stdout (detecção de "Done (", causa de crash,
    // entrada/saída de jogador) em tudo que chega.
    let pty_system = portable_pty::native_pty_system();
    let pty_pair = pty_system
        .openpty(portable_pty::PtySize { rows: 50, cols: 200, pixel_width: 0, pixel_height: 0 })
        .map_err(|e| {
            let msg = format!("Falha ao alocar pseudo-terminal para o Java: {}", e);
            log_to_file(&app, &msg);
            msg
        })?;

    // NOTA: uma tentativa anterior envolvia isto num "cmd.exe /c chcp 65001 & ..."
    // pra forçar a code page do console pra UTF-8. Revertido: o próprio
    // portable-pty já aplica seu escaping padrão de argumento em cada `.arg()`
    // — como a string montada à mão já continha aspas próprias ao redor do
    // caminho do java, elas saíam escapadas em dobro (`\"`), e o cmd.exe não
    // reconhecia mais o comando. Também tentei mudar a code page depois do
    // spawn via AttachConsole+SetConsoleCP/SetConsoleOutputCP (sem precisar
    // de cmd.exe nenhum) — não resolveu: a JVM aparentemente decide sua
    // codificação de console durante a própria inicialização, então nossa
    // mudança (feita alguns milissegundos DEPOIS do spawn, pelo processo pai)
    // provavelmente chega tarde demais, depois da JVM já ter lido/decidido.
    //
    // A correção de verdade: "chcp 65001" tem que rodar ANTES do Java, no
    // MESMO console (não como um passo separado do processo pai). O erro de
    // aspas duplicadas de antes veio de eu ter montado a linha de comando
    // inteira como UMA string com aspas próprias em volta do caminho do
    // Java — o CommandBuilder já escapa cada `.arg()` que recebe (conferido
    // no código-fonte da crate: `append_quoted` em cmdbuilder.rs só adiciona
    // aspas quando o argumento tem espaço/aspas, e escapa aspas internas),
    // então minhas aspas manuais viravam uma segunda camada de escaping que
    // o cmd.exe não sabia interpretar de volta. A correção é dar cada parte
    // (chcp, 65001, &, o caminho do java, cada arg) como um `.arg()`
    // separado — o CommandBuilder cuida de aspas por conta própria, e só
    // onde for realmente necessário (ex: se o caminho tiver espaço).
    let mut cmd = if cfg!(target_os = "windows") {
        let mut c = portable_pty::CommandBuilder::new("cmd.exe");
        c.arg("/c");
        c.arg("chcp");
        c.arg("65001");
        c.arg("&");
        c.arg(&java_path);
        for a in &args {
            c.arg(a);
        }
        c
    } else {
        let mut c = portable_pty::CommandBuilder::new(&java_path);
        c.args(&args);
        c
    };
    cmd.cwd(&server_dir);
    // Convenção universal (Unix e bibliotecas de terminal cross-platform,
    // JLine incluso — usado pelo console do Forge) pra sinalizar "não faça
    // truques de terminal esperto" — mais confiável que uma flag de sistema
    // específica de uma versão de biblioteca (a flag -Djline.terminal=...
    // que tentei antes é só pro JLine 2.x; Forge moderno tende a empacotar
    // JLine 3.x, que ignora essa flag e olha isto aqui em vez disso).
    cmd.env("TERM", "dumb");

    let child = pty_pair.slave.spawn_command(cmd).map_err(|e| {
        let msg = format!("Falha ao iniciar Java: {}", e);
        log_to_file(&app, &msg);
        msg
    })?;
    // Recomendado pela própria portable-pty: soltar o lado "slave" no processo
    // pai assim que o filho for criado — o filho já tem sua própria referência.
    drop(pty_pair.slave);

    // Amarrar ao job object: se o app morrer (fechado ou finalizado à força),
    // o Windows mata o servidor Minecraft junto em vez de deixá-lo órfão.
    let mc_pid = child.process_id().unwrap_or(0);
    if mc_pid != 0 {
        job_object::track_process(mc_pid);
    } else {
        log_to_file(&app, "[MC] Aviso: não consegui obter o PID do processo (job object não aplicado).");
    }

    let pty_reader = pty_pair.master.try_clone_reader().map_err(|e| {
        let msg = format!("Falha ao abrir leitura do pseudo-terminal: {}", e);
        log_to_file(&app, &msg);
        msg
    })?;
    let pty_writer = pty_pair.master.take_writer().map_err(|e| {
        let msg = format!("Falha ao abrir escrita do pseudo-terminal: {}", e);
        log_to_file(&app, &msg);
        msg
    })?;

    // Guardar processo e stdin (aqui, o "writer" do PTY) no estado global
    {
        state.minecraft_stop_requested.store(false, Ordering::SeqCst);
        // Reseta para esta nova execução — sem isso, um restart reaproveitaria o
        // "true" da execução anterior e get_system_status reportaria "online"
        // antes mesmo do servidor novo terminar de subir (ver bug do bootstrap
        // do Fabric: a instalação inicial mantém o processo vivo por minutos
        // sem abrir a porta nem imprimir "Done (").
        state.minecraft_was_online.store(false, Ordering::SeqCst);
        state.minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner()).clear();
        perf::reset_for_start(&server_dir);
        *state.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner()) = Some(pty_writer);
        *state.minecraft_process.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        *state.minecraft_last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    // --- Nomes dos crash-reports ANTES de o servidor iniciar ---
    // Guardamos os NOMES (não só a contagem) dos arquivos na pasta crash-reports
    // (se existir) para comparar quando o servidor fechar. Isso permite, além de
    // detectar que houve um crash, identificar QUAL arquivo é o novo e ler seu
    // conteúdo para o analisador de causas (crashAnalyzer.ts no frontend).
    let crash_reports_before: std::collections::HashSet<String> = {
        let crash_dir = std::path::Path::new(&server_dir).join("crash-reports");
        if crash_dir.exists() && crash_dir.is_dir() {
            match std::fs::read_dir(&crash_dir) {
                Ok(entries) => entries
                    .flatten()
                    .filter(|e| e.metadata().map(|m| m.is_file()).unwrap_or(false))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect(),
                Err(_) => std::collections::HashSet::new(),
            }
        } else {
            std::collections::HashSet::new()
        }
    };
    log_to_file(&app, &format!("[MC] Contagem de crash-reports antes de iniciar: {}", crash_reports_before.len()));

    // --- Thread de leitura do PTY (stdout+stderr combinados) ---
    // `pty_pair.master` precisa continuar vivo enquanto o reader/writer
    // clonados dele estiverem em uso — movido pra dentro desta thread só pra
    // não ser descartado cedo demais (não é usado diretamente aqui).
    // Novo servidor, console novo (os números das linhas não recomeçam: ver console_buffer.rs).
    console_buffer::clear();
    let app_pty = app.clone();
    let server_dir_pty = server_dir.clone();
    let state_pty_handle = app.state::<AppState>().inner() as *const AppState as usize;
    let pty_master_keepalive = pty_pair.master;
    std::thread::spawn(move || {
        let _keepalive = pty_master_keepalive;
        let reader = BufReader::new(pty_reader);
        for line in reader.lines() {
            match line {
                Ok(raw_l) => {
                    let l = strip_leading_jline_prompt(&strip_ansi_codes(&raw_l));
                    log_to_file(&app_pty, &format!("[MC-PTY] {}", l));
                    // Resposta a uma pergunta de TPS feita pelo próprio app: não vai para o console (ver perf.rs).
                    if !perf::on_line(&app_pty, &l) {
                        console_buffer::emit(&app_pty, &l);
                        panel_agent::push_minecraft_log_line(&l);
                    }
                    let state_ref = unsafe { &*(state_pty_handle as *const AppState) };
                    // Detect server ready line
                    if is_server_ready_line(&l) {
                        // Marcar que o servidor ficou online (para a thread de polling TCP
                        // não emitir "crashed" quando o servidor for parado depois)
                        state_ref.minecraft_was_online.store(true, Ordering::SeqCst);
                        let _ = app_pty.emit("minecraft-status-changed", "online");
                        report_mc_status(&app_pty, state_ref, "online");
                        notifier::server_online(&app_pty, &server_dir_pty);
                    }
                    // Guardar a causa raiz do crash (primeiro padrão reconhecido vence —
                    // erros em cascata depois costumam ser só consequência do primeiro).
                    if let Some(cause) = detect_known_mc_error(&l) {
                        let mut last_error = state_ref.minecraft_last_error.lock().unwrap_or_else(|e| e.into_inner());
                        if last_error.is_none() {
                            *last_error = Some(cause);
                        }
                    }
                    // Manter a contagem de jogadores online (ver comentário no campo
                    // minecraft_online_players) em sincronia com o mesmo log que o
                    // frontend já usa para o painel de Jogadores.
                    if let Some((name, joined)) = parse_player_event(&l) {
                        let newly_joined = {
                            let mut players = state_ref.minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner());
                            if joined {
                                players.insert(name.clone())
                            } else {
                                players.remove(&name);
                                false
                            }
                        };
                        if newly_joined {
                            notifier::player_joined(&app_pty, &server_dir_pty, &name);
                        }
                    }
                    // Resposta do comando `list` (pedido pelo painel web ao
                    // conectar/atualizar): reconcilia a lista com o que o servidor
                    // diz de fato, corrigindo entradas que o log não pegou (app
                    // aberto com o servidor já no ar, mensagem customizada de
                    // plugin). Formato duvidoso -> None -> mantém a lista atual.
                    if let Some(names) = players::parse_list_response(&l) {
                        let mut players = state_ref.minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner());
                        *players = names.into_iter().collect();
                    }
                }
                Err(_) => break,
            }
        }
    });

    // --- Rotina de polling TCP para detectar quando o servidor está online ---
    // Reusa `server_port` já resolvido acima (server.properties, com fallback em local_port).
    let app_tcp = app.clone();
    let server_dir_tcp = server_dir.clone();
    let state_tcp_handle = app.state::<AppState>().inner() as *const AppState as usize;
    tauri::async_runtime::spawn(async move {
        loop {
            // Verifica se o processo ainda está vivo
            let process_alive = {
                // SAFETY: o ponteiro é válido enquanto o AppState existir (vive todo o app)
                let state_ref = unsafe { &*(state_tcp_handle as *const AppState) };
                let mut guard = state_ref.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut child) = *guard {
                    matches!(child.try_wait(), Ok(None))
                } else {
                    false
                }
            };

            if !process_alive {
                // O processo morreu antes de conseguirmos conectar via TCP.
                // NÃO emitimos "crashed" aqui porque a thread de monitoramento
                // (mais abaixo) já cuida disso usando exit code + crash-reports
                // + flag stop_requested. Esta thread só existe para detectar
                // quando o servidor fica online via TCP.
                log_to_file(&app_tcp, "[MC] Processo Java terminou antes do TCP conectar. Monitor thread cuidará da detecção.");
                break;
            }

            // Tenta conectar na porta do servidor
            let addr = format!("127.0.0.1:{}", server_port);
            if TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_millis(500)).is_ok() {
                log_to_file(&app_tcp, &format!("[MC] Servidor online na porta {}!", server_port));
                // Marcar que o servidor ficou online (para referência)
                let state_ref = unsafe { &*(state_tcp_handle as *const AppState) };
                state_ref.minecraft_was_online.store(true, Ordering::SeqCst);
                let _ = app_tcp.emit("minecraft-status-changed", "online");
                report_mc_status(&app_tcp, state_ref, "online");
                notifier::server_online(&app_tcp, &server_dir_tcp);
                break;
            }

            // Espera 1 segundo antes da próxima tentativa
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    // --- Thread de amostragem periódica de RAM/CPU (saúde de hardware) ---
    // Alimenta o evento "mc-resource-sample" (indicador de saúde na UI) e
    // `minecraft_last_resource_sample` (usado para enriquecer o diagnóstico
    // de crash com o retrato de hardware do sistema pouco antes do problema).
    // Um único `System` é mantido vivo entre iterações para que o cálculo de
    // uso de CPU seja um delta correto (não a média desde o boot da máquina).
    let app_resources = app.clone();
    let server_dir_resources = server_dir.clone();
    auto_backup::reset_safety_net();
    notifier::reset_disk_watch();
    let state_resources_handle = app.state::<AppState>().inner() as *const AppState as usize;
    std::thread::spawn(move || {
        let mut sys = System::new_all();
        loop {
            let state_ref = unsafe { &*(state_resources_handle as *const AppState) };
            let process_alive = {
                let mut guard = state_ref.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut child) = *guard {
                    matches!(child.try_wait(), Ok(None))
                } else {
                    false
                }
            };
            if !process_alive {
                break;
            }

            // Reafirma "online" para a API Central a cada volta (~15 s): quem decide se vai mesmo é mc_report —
            // só quando algo mudou (jogador entrou/saiu...) ou no sinal de vida (a central considera o status velho
            // depois de 5 min). Antes mandava a cada ~45 s mudando ou não, o que enchia a cota de escrita da central.
            report_mc_status(&app_resources, state_ref, "online");

            // Backup de segurança para sessões longas que ninguém para (ver auto_backup.rs): este tick de ~15 s é o relógio.
            auto_backup::tick_safety_net(&app_resources, &server_dir_resources);
            notifier::disk_tick(&app_resources, &server_dir_resources);

            // No Windows, mc_pid é o PID do `cmd.exe` usado só como wrapper (ver
            // início de start_minecraft_server — roda "chcp 65001" antes do Java).
            // Amostrar mc_pid direto mediria o cmd.exe, praticamente ocioso, não o
            // java.exe de verdade — quebrando silenciosamente o diagnóstico de RAM
            // (achado de pré-lançamento). Resolve o PID real do Java a cada
            // iteração via job_object::child_pids_of (mesmo mecanismo que
            // kill_process_tree já usa pra achar o java.exe filho do cmd.exe);
            // sem wrapper (não-Windows, ou ainda não deu tempo do cmd.exe
            // spawnar o Java) cai de volta pro próprio mc_pid.
            let sampled_pid = Pid::from_u32(job_object::child_pids_of(mc_pid).into_iter().next().unwrap_or(mc_pid));

            sys.refresh_cpu_usage();
            sys.refresh_memory();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[sampled_pid]), true);

            let (process_ram_mb, process_cpu_percent) = match sys.process(sampled_pid) {
                Some(p) => (Some(p.memory() / 1024 / 1024), Some(p.cpu_usage())),
                None => (None, None),
            };

            let sample = ResourceSample {
                total_ram_mb: sys.total_memory() / 1024 / 1024,
                available_ram_mb: sys.available_memory() / 1024 / 1024,
                cpu_usage_percent: sys.global_cpu_usage(),
                cpu_cores: sys.cpus().len(),
                allocated_ram_mb: u64::from(ram_gb) * 1024,
                process_ram_mb,
                process_cpu_percent,
            };

            *state_ref.minecraft_last_resource_sample.lock().unwrap_or_else(|e| e.into_inner()) = Some(sample.clone());
            let _ = app_resources.emit("mc-resource-sample", sample);

            // TPS/tempo por tick: pergunta ao console (só depois de o servidor estar online).
            if state_ref.minecraft_was_online.load(Ordering::SeqCst) {
                perf::probe(&app_resources, state_ref);
            }

            std::thread::sleep(Duration::from_secs(15));
        }
    });

    // --- Thread de monitoramento de saída (detecção de crash pós-inicialização) ---
    // Usamos TRÊS estratégias para distinguir parada normal de crash:
    //
    // 1. Código de saída (exit code):
    //    - 0: O servidor recebeu "stop" e salvou o mundo normalmente.
    //    - != 0 (ex: 1, 130, -1): O servidor crashou ou foi morto abruptamente.
    //
    // 2. Pasta crash-reports (comparação antes/depois):
    //    - Antes de iniciar o servidor, contamos quantos arquivos existem em crash-reports/.
    //    - Quando o servidor fecha, contamos novamente.
    //    - Se o número aumentou, significa que houve um NOVO crash durante a execução.
    //    - Isso é mais confiável que verificar "últimos 5 segundos", pois a pasta
    //      crash-reports só é criada quando ocorre o primeiro crash.
    //
    // 3. Flag minecraft_stop_requested (AtomicBool - lock-free):
    //    - Fallback: se o usuário clicou em "Parar Servidor" ou digitou "stop" no console.
    //
    // DEBUG: Todas as variáveis são logadas em cubeforge_debug.log para diagnóstico.
    let app_monitor = app.clone();
    let server_dir_monitor = server_dir.clone();
    let state_monitor_handle = app.state::<AppState>().inner() as *const AppState as usize;
    let ram_gb_monitor = ram_gb;
    std::thread::spawn(move || {
        log_to_file(&app_monitor, &format!("[MC-DEBUG] Thread de monitoramento iniciada. crash_reports_before={}", crash_reports_before.len()));
        
        // Aguarda o processo terminar via polling não-bloqueante (try_wait), soltando
        // o lock entre uma tentativa e outra — mesmo padrão já usado pelas threads de
        // TCP-poll e de amostragem de recursos logo abaixo.
        //
        // ANTES isso era um child.wait() (bloqueante) chamado SEGURANDO o lock de
        // `minecraft_process` — como wait() só retorna quando o processo termina
        // (minutos/horas depois), o Mutex ficava preso pelo tempo de vida INTEIRO do
        // servidor. Toda outra thread que precisasse dele (a de polling TCP, e
        // principalmente a de amostragem de recursos, que reafirma "online" pra API
        // Central a cada ~45s pra não deixar o registro — TTL de 90s no Worker —
        // expirar) ficava bloqueada pra sempre tentando adquiri-lo. Resultado: a
        // reafirmação periódica travava assim que essa thread pegava o lock (early
        // demais pra qualquer outra conseguir a vez), o status na API Central expirava
        // sozinho ~90s depois e nunca mais era renovado — mesmo com o servidor 100%
        // saudável — até alguém reiniciar o processo Java e sortear uma nova corrida
        // pelo lock.
        log_to_file(&app_monitor, "[MC-DEBUG] Aguardando saída do processo (polling não-bloqueante)...");
        let exit_code = loop {
            let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
            let mut guard = state_ref.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        // portable_pty::ExitStatus não tem .code() (Option<i32>) como
                        // std::process::ExitStatus — só .exit_code() (u32), sempre presente.
                        let code = Some(status.exit_code() as i32);
                        log_to_file(&app_monitor, &format!("[MC-DEBUG] try_wait() detectou saída. exit_code() = {:?}", code));
                        break code;
                    }
                    Ok(None) => {
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    Err(e) => {
                        log_to_file(&app_monitor, &format!("[MC-DEBUG] Erro em try_wait(): {}", e));
                        break None;
                    }
                },
                None => {
                    log_to_file(&app_monitor, "[MC-DEBUG] minecraft_process = None! Nenhum child para aguardar.");
                    break None;
                }
            }
        };

        log_to_file(&app_monitor, &format!("[MC] Processo Java encerrado. Código de saída: {:?}", exit_code));

        // Estratégia 1: Exit code
        let exit_code_ok = exit_code == Some(0);
        log_to_file(&app_monitor, &format!("[MC-DEBUG] exit_code_ok (== Some(0)): {}", exit_code_ok));

        // Estratégia 2: Comparar crash-reports antes vs depois (por NOME, não só
        // contagem — assim identificamos QUAL arquivo é novo para ler seu conteúdo).
        let crash_dir_monitor = std::path::Path::new(&server_dir_monitor).join("crash-reports");
        let crash_reports_after: std::collections::HashSet<String> = if crash_dir_monitor.exists() && crash_dir_monitor.is_dir() {
            match std::fs::read_dir(&crash_dir_monitor) {
                Ok(entries) => entries
                    .flatten()
                    .filter(|e| e.metadata().map(|m| m.is_file()).unwrap_or(false))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect(),
                Err(_) => std::collections::HashSet::new(),
            }
        } else {
            std::collections::HashSet::new()
        };
        let new_crash_report_names: Vec<&String> = crash_reports_after.difference(&crash_reports_before).collect();
        let has_new_crash_report = !new_crash_report_names.is_empty();
        log_to_file(&app_monitor, &format!("[MC-DEBUG] crash_reports_after={}, crash_reports_before={}, has_new_crash_report={}",
            crash_reports_after.len(), crash_reports_before.len(), has_new_crash_report));

        // Entre os arquivos novos (normalmente só um), pega o mais recente por
        // data de modificação e lê seu conteúdo para o analisador de causas do frontend.
        const CRASH_TEXT_CAP: usize = 60_000;
        let newest_crash_report: Option<(String, std::path::PathBuf)> = new_crash_report_names
            .iter()
            .filter_map(|name| {
                let path = crash_dir_monitor.join(name);
                let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                modified.map(|m| (m, (*name).clone(), path))
            })
            .max_by_key(|(m, _, _)| *m)
            .map(|(_, name, path)| (name, path));
        let crash_report_file = newest_crash_report.as_ref().map(|(name, _)| name.clone());
        let crash_report_text = newest_crash_report
            .as_ref()
            .and_then(|(_, path)| std::fs::read_to_string(path).ok())
            .map(|s| truncate_chars(&s, CRASH_TEXT_CAP));

        // Estratégia 3: Flag de parada solicitada (AtomicBool - lock-free)
        let stop_requested = {
            let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
            let val = state_ref.minecraft_stop_requested.load(Ordering::SeqCst);
            log_to_file(&app_monitor, &format!("[MC-DEBUG] minecraft_stop_requested (AtomicBool) = {}", val));
            val
        };

        // Lógica de decisão final (ver decide_mc_shutdown_outcome):
        // - Se exit code == 0: parada NORMAL (servidor salvou e fechou após "stop")
        // - Se crash_reports aumentou: CRASH (Minecraft gerou novo crash-report)
        // - Se stop_requested == true: parada NORMAL (usuário pediu, pode ter sido kill forçado)
        // - Caso contrário: CRASH (exit code != 0, sem crash-report, sem parada solicitada)
        let outcome = decide_mc_shutdown_outcome(exit_code, stop_requested, has_new_crash_report);

        log_to_file(&app_monitor, &format!("[MC-DEBUG] Decisão final: outcome={:?} (exit_code_ok={}, stop_requested={}, has_new_crash_report={})",
            outcome, exit_code_ok, stop_requested, has_new_crash_report));

        // Causa específica capturada pelas threads de stdout/stderr (se alguma).
        let known_cause = {
            let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
            state_ref.minecraft_last_error.lock().unwrap_or_else(|e| e.into_inner()).take()
        };

        if outcome == McShutdownOutcome::Normal {
            log_to_file(&app_monitor, "[MC] Parada NORMAL detectada. Emitindo 'offline'.");
            // Antes do evento: quando a interface perceber que parou, `auto_backup_busy` já diz que há backup a caminho.
            auto_backup::on_server_stopped(&app_monitor, &server_dir_monitor, false);
            // "Desligou": só quando o servidor chegou a ficar no ar (uma subida que falhou não vira aviso de parada).
            if unsafe { &*(state_monitor_handle as *const AppState) }.minecraft_was_online.load(Ordering::SeqCst) {
                notifier::server_stopped(&app_monitor, &server_dir_monitor);
            }
            let _ = app_monitor.emit("minecraft-status-changed", "offline");
            let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
            report_mc_status(&app_monitor, state_ref, "offline");
        } else {
            let reason = if has_new_crash_report {
                "via crash-reports".to_string()
            } else {
                format!("exit_code={:?}, stop_requested={}, crash_reports_aumentou={}", exit_code, stop_requested, has_new_crash_report)
            };
            log_to_file(&app_monitor, &format!("[MC] CRASH detectado ({}). Causa conhecida: {:?}. Emitindo 'crashed'.", reason, known_cause));
            auto_backup::on_server_stopped(&app_monitor, &server_dir_monitor, true);
            notifier::server_crashed(&app_monitor, &server_dir_monitor, known_cause.as_ref().map(|(_, title, _)| title.as_str()));
            let _ = app_monitor.emit("minecraft-status-changed", "crashed");
            let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
            report_mc_status(&app_monitor, state_ref, "crashed");

            // Sem crash-report novo (crash nativo da JVM, OOM muito cedo, etc):
            // cai para a cauda de logs/latest.log, que ainda dá contexto pro analisador.
            let crash_report_text = crash_report_text.or_else(|| read_log_tail(&server_dir_monitor, 200));

            // Última amostra de RAM/CPU do sistema (thread de amostragem periódica) —
            // dá ao frontend o retrato de hardware de pouco antes do crash, para
            // diferenciar "aumente a RAM alocada" de "o computador não tem RAM suficiente".
            let resource_snapshot = {
                let state_ref = unsafe { &*(state_monitor_handle as *const AppState) };
                state_ref.minecraft_last_resource_sample.lock().unwrap_or_else(|e| e.into_inner()).clone()
            };

            let (code, title, message) = known_cause.unwrap_or_else(|| (
                "unknown_crash".to_string(),
                "O servidor Minecraft travou".to_string(),
                "O processo encerrou de forma inesperada. Veja o console do servidor para mais detalhes.".to_string(),
            ));
            let _ = app_monitor.emit("mc-diagnostic", DiagnosticPayload {
                level: "critical".to_string(),
                title,
                message,
                detail: Some(format!("exit_code={:?}", exit_code)),
                code: Some(code),
                crash_report_text,
                crash_report_file,
                resource_snapshot,
                allocated_ram_mb: Some((ram_gb_monitor as u64) * 1024),
            });
        }
    });

    Ok(())
}

/// Executa o instalador do Forge (java -jar installer.jar --installServer).
/// Como o processo de instalação pode demorar vários minutos, este comando
/// roda em background e emite eventos de progresso.
#[tauri::command]
async fn run_forge_installer(
    app: tauri::AppHandle,
    java_path: String,
    installer_path: String,
) -> Result<(), String> {
    check_app_java_path(&java_path)?;
    log_to_file(&app, &format!("=== INSTALANDO FORGE (java={}, installer={}) ===", java_path, installer_path));
    
    // Extrair diretório do installer
    let server_dir = std::path::Path::new(&installer_path)
        .parent()
        .ok_or_else(|| tr!("mc.installerPath"))?
        .to_string_lossy()
        .to_string();
    
    // Construir argumentos
    let args = vec![
        "-jar".to_string(),
        installer_path.clone(),
        "--installServer".to_string(),
    ];
    
    log_to_file(&app, &format!("Executando: {} {:?} em {}", java_path, args, server_dir));
    
    // Iniciar processo Java com stdin/stdout/stderr redirecionados
    let mut child = silent_command(&java_path)
        .args(&args)
        .current_dir(&server_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            let msg = format!("Falha ao iniciar instalador do Forge: {}", e);
            log_to_file(&app, &msg);
            msg
        })?;

    job_object::track_process(child.id());

    // Thread de leitura de stdout
    let app_stdout = app.clone();
    if let Some(stdout_pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        log_to_file(&app_stdout, &format!("[Forge-Installer] {}", l));
                    }
                    Err(_) => break,
                }
            }
        });
    }
    
    // Thread de leitura de stderr
    let app_stderr = app.clone();
    if let Some(stderr_pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        log_to_file(&app_stderr, &format!("[Forge-Installer-ERR] {}", l));
                    }
                    Err(_) => break,
                }
            }
        });
    }
    
    // Aguardar o instalador terminar (pode levar vários minutos)
    // Timeout de 10 minutos
    let start = Instant::now();
    let timeout = Duration::from_secs(600); // 10 minutos
    let app_wait = app.clone();
    
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > timeout {
                    log_to_file(&app_wait, "[Forge-Installer] Timeout de 10 minutos excedido. Matando processo...");
                    let _ = child.kill();
                    return Err(tr!("mc.forgeTimeout"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                log_to_file(&app_wait, &format!("[Forge-Installer] Erro ao aguardar: {}", e));
                return Err(tr!("mc.forgeWait", error = e));
            }
        }
    };
    
    if !exit_status.success() {
        let msg = tr!("mc.forgeFailed", code = format!("{:?}", exit_status.code()));
        log_to_file(&app, &msg);
        return Err(msg);
    }
    
    log_to_file(&app, "[Forge-Installer] Instalação concluída com sucesso!");
    Ok(())
}

/// Executa o instalador do Fabric em modo cliente (java -jar installer.jar
/// client -dir <.minecraft real> -mcversion X -noprofile), instalando o mod
/// loader no cliente do CONVIDADO (não o servidor — esse é `installFabricServer`
/// no TS, que não usa instalador nenhum). `-noprofile` evita que o instalador
/// mexa em launcher_profiles.json sozinho (ele teria que adivinhar qual
/// variante do arquivo usar, e pode travar pedindo input se detectar mais de
/// uma instalação de launcher) — quem cria/seleciona o perfil é sempre o
/// `prepare_launcher_profile`, de forma consistente com Vanilla/Paper.
///
/// A versão do loader não é escolhida explicitamente (fica a cargo do
/// instalador pegar a mais recente estável): diferente do Forge, o Fabric
/// Loader é desenhado pra ser compatível entre builds, então não precisamos
/// saber a versão exata que o host está usando.
///
/// Retorna o ID da versão instalada (ex: "fabric-loader-0.16.9-1.20.1"),
/// detectado comparando o conteúdo de "<.minecraft>/versions/" antes e
/// depois de rodar o instalador.
#[tauri::command]
async fn run_fabric_client_installer(
    app: tauri::AppHandle,
    java_path: String,
    installer_path: String,
    mc_version: String,
) -> Result<String, String> {
    check_app_java_path(&java_path)?;
    log_to_file(&app, &format!("=== INSTALANDO FABRIC CLIENT (java={}, installer={}, mc={}) ===", java_path, installer_path, mc_version));

    let minecraft_dir = find_minecraft_dir(&app)
        .ok_or_else(|| tr!("mc.installNotFound"))?;

    let list_versions = |dir: &std::path::Path| -> std::collections::HashSet<String> {
        std::fs::read_dir(dir.join("versions"))
            .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
            .unwrap_or_default()
    };
    let versions_before = list_versions(&minecraft_dir);

    let args = vec![
        "-jar".to_string(),
        installer_path.clone(),
        "client".to_string(),
        "-dir".to_string(),
        minecraft_dir.to_string_lossy().to_string(),
        "-mcversion".to_string(),
        mc_version.clone(),
        "-noprofile".to_string(),
    ];

    log_to_file(&app, &format!("Executando: {} {:?}", java_path, args));

    let mut child = silent_command(&java_path)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            let msg = format!("Falha ao iniciar instalador do Fabric: {}", e);
            log_to_file(&app, &msg);
            msg
        })?;

    job_object::track_process(child.id());

    let app_stdout = app.clone();
    if let Some(stdout_pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => log_to_file(&app_stdout, &format!("[Fabric-Installer] {}", l)),
                    Err(_) => break,
                }
            }
        });
    }

    let app_stderr = app.clone();
    if let Some(stderr_pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => log_to_file(&app_stderr, &format!("[Fabric-Installer-ERR] {}", l)),
                    Err(_) => break,
                }
            }
        });
    }

    // O instalador do Fabric é leve (não baixa o client inteiro, só o loader) —
    // 5 minutos é folga de sobra, mas mantém o mesmo teto do Forge por segurança.
    let start = Instant::now();
    let timeout = Duration::from_secs(300);
    let app_wait = app.clone();

    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > timeout {
                    log_to_file(&app_wait, "[Fabric-Installer] Timeout de 5 minutos excedido. Matando processo...");
                    let _ = child.kill();
                    return Err(tr!("mc.fabricTimeout"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                log_to_file(&app_wait, &format!("[Fabric-Installer] Erro ao aguardar: {}", e));
                return Err(tr!("mc.fabricWait", error = e));
            }
        }
    };

    if !exit_status.success() {
        let msg = tr!("mc.fabricFailed", code = format!("{:?}", exit_status.code()));
        log_to_file(&app, &msg);
        return Err(msg);
    }

    let versions_after = list_versions(&minecraft_dir);
    let suffix = format!("-{}", mc_version);
    let new_version = versions_after
        .difference(&versions_before)
        .find(|v| v.starts_with("fabric-loader-") && v.ends_with(&suffix))
        .cloned()
        .or_else(|| {
            // Fallback: se o instalador já tinha rodado antes (ex: tentativa anterior
            // que falhou na etapa de perfil), a versão pode já existir e não aparecer
            // como "nova" — procura em todo o conjunto, não só na diferença.
            versions_after
                .iter()
                .find(|v| v.starts_with("fabric-loader-") && v.ends_with(&suffix))
                .cloned()
        });

    match new_version {
        Some(v) => {
            log_to_file(&app, &format!("[Fabric-Installer] Instalação concluída: {}", v));
            Ok(v)
        }
        None => {
            let msg = tr!("mc.fabricNoVersion");
            log_to_file(&app, &msg);
            Err(msg)
        }
    }
}

/// Executa o instalador oficial do Forge/NeoForge em modo cliente
/// (java -jar installer.jar --installClient <.minecraft real>), instalando o
/// mod loader no cliente do CONVIDADO — mesmo jar universal (client+server)
/// já usado por `run_forge_installer` para o lado do servidor, só muda a flag.
///
/// Diferente do Fabric, o instalador do Forge SEMPRE grava um perfil mínimo em
/// launcher_profiles.json (nome/tipo/lastVersionId/icon; sem gameDir nem
/// selectedProfile) — não há flag pra suprimir isso, então deixamos acontecer
/// e complementamos depois com `prepare_launcher_profile` (isolação de
/// instância + seleção), do mesmo jeito que fazemos pro perfil que o Fabric
/// cria via `-noprofile` + nosso próprio código. Se nenhum dos dois arquivos
/// de perfil existir no `.minecraft` do convidado, o instalador falha sozinho
/// com uma mensagem clara pedindo pra rodar o launcher pelo menos uma vez.
///
/// Diferente do Fabric Loader (compatível entre builds), o Forge quebra
/// compatibilidade com frequência entre versões — por isso `forge_version`
/// aqui é sempre a build EXATA que o host está rodando (vem da API Central),
/// não "a mais recente".
#[tauri::command]
async fn run_forge_client_installer(
    app: tauri::AppHandle,
    java_path: String,
    installer_path: String,
    mc_version: String,
    forge_version: String,
) -> Result<String, String> {
    check_app_java_path(&java_path)?;
    log_to_file(&app, &format!("=== INSTALANDO FORGE CLIENT (java={}, installer={}, mc={}, forge={}) ===", java_path, installer_path, mc_version, forge_version));

    let minecraft_dir = find_minecraft_dir(&app)
        .ok_or_else(|| tr!("mc.installNotFound"))?;

    let list_versions = |dir: &std::path::Path| -> std::collections::HashSet<String> {
        std::fs::read_dir(dir.join("versions"))
            .map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
            .unwrap_or_default()
    };
    let versions_before = list_versions(&minecraft_dir);

    let args = vec![
        "-jar".to_string(),
        installer_path.clone(),
        "--installClient".to_string(),
        minecraft_dir.to_string_lossy().to_string(),
    ];

    log_to_file(&app, &format!("Executando: {} {:?}", java_path, args));

    let mut child = silent_command(&java_path)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            let msg = format!("Falha ao iniciar instalador do Forge: {}", e);
            log_to_file(&app, &msg);
            msg
        })?;

    job_object::track_process(child.id());

    let app_stdout = app.clone();
    if let Some(stdout_pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => log_to_file(&app_stdout, &format!("[Forge-Client-Installer] {}", l)),
                    Err(_) => break,
                }
            }
        });
    }

    let app_stderr = app.clone();
    if let Some(stderr_pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => log_to_file(&app_stderr, &format!("[Forge-Client-Installer-ERR] {}", l)),
                    Err(_) => break,
                }
            }
        });
    }

    let start = Instant::now();
    let timeout = Duration::from_secs(600);
    let app_wait = app.clone();

    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > timeout {
                    log_to_file(&app_wait, "[Forge-Client-Installer] Timeout de 10 minutos excedido. Matando processo...");
                    let _ = child.kill();
                    return Err(tr!("mc.forgeTimeout"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                log_to_file(&app_wait, &format!("[Forge-Client-Installer] Erro ao aguardar: {}", e));
                return Err(tr!("mc.forgeWait", error = e));
            }
        }
    };

    if !exit_status.success() {
        let msg = tr!("mc.forgeFailedClient", code = format!("{:?}", exit_status.code()));
        log_to_file(&app, &msg);
        return Err(msg);
    }

    let versions_after = list_versions(&minecraft_dir);
    let new_version = versions_after
        .difference(&versions_before)
        .find(|v| v.contains(&forge_version))
        .cloned()
        .or_else(|| {
            versions_after
                .iter()
                .find(|v| v.contains(&forge_version))
                .cloned()
        });

    match new_version {
        Some(v) => {
            log_to_file(&app, &format!("[Forge-Client-Installer] Instalação concluída: {}", v));
            Ok(v)
        }
        None => {
            let msg = tr!("mc.forgeNoVersion");
            log_to_file(&app, &msg);
            Err(msg)
        }
    }
}

/// Para o servidor de Minecraft enviando o comando `stop` via stdin.
/// Força a finalização se demorar mais de 15 segundos.
#[tauri::command]
async fn stop_minecraft_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    stop_minecraft_server_internal(&app, &state).await;
    Ok(())
}

async fn stop_minecraft_server_internal(
    app: &tauri::AppHandle,
    state: &tauri::State<'_, AppState>,
) {
    log_to_file(app, "=== PARANDO SERVIDOR MC ===");
    
    // Marcar que a parada foi solicitada pelo usuário (não é crash)
    // Usamos AtomicBool (lock-free) para evitar deadlock com o lock de minecraft_process
    state.minecraft_stop_requested.store(true, Ordering::SeqCst);

    // Enviar comando `stop` para o stdin do servidor
    let has_stdin = {
        let mut stdin_guard = state.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut stdin) = *stdin_guard {
            // \r\n, não só \n: o "stdin" agora é a entrada de um pseudo-terminal
            // (ver start_minecraft_server) — o console do Windows completa uma
            // linha de entrada ao ver Enter (\r), igual digitação de verdade,
            // não no \n que bastava com o pipe simples de antes.
            let _ = stdin.write_all(b"stop\r\n");
            let _ = stdin.flush();
            true
        } else {
            false
        }
    };

    if !has_stdin {
        // Nenhum servidor rodando
        return;
    }

    // Emitir status de parada
    let _ = app.emit("minecraft-status-changed", "stopping");
    report_mc_status(app, state.inner(), "stopping");

    // Aguardar até 45 segundos pelo processo encerrar de forma limpa (salvar o mundo
    // de um servidor grande/com mods pode passar de 15 s; matar no meio corrompe dados).
    for _ in 0..45 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let still_running = {
            let mut guard = state.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut child) = *guard {
                matches!(child.try_wait(), Ok(None))
            } else {
                false
            }
        };
        if !still_running { break; }
    }

    // Forçar finalização se ainda estiver rodando
    {
        let mut guard = state.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut child) = *guard {
            if matches!(child.try_wait(), Ok(None)) {
                log_to_file(app, "[MC] Forçando encerramento do processo Java.");
                // O processo rastreado aqui é o cmd.exe que envolve o Java
                // (ver start_minecraft_server — precisa dele pra rodar
                // "chcp 65001" antes do Java começar). Matar só o cmd.exe
                // não mata o java.exe filho dele.
                if let Some(pid) = child.process_id() {
                    job_object::kill_process_tree(pid);
                }
                let _ = child.kill();
            }
        }
        // Limpar o processo do estado
        *guard = None;
    }
    *state.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
    // Sem processo não há ninguém online — o log de "left the game" pode não
    // chegar a tempo (ou nunca, se o processo foi morto à força).
    state.minecraft_online_players.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Envia um comando de texto para o stdin do servidor Minecraft.
/// Permite controlar o servidor diretamente pelo console do CubeForge.
#[tauri::command]
async fn send_minecraft_command(
    state: tauri::State<'_, AppState>,
    command: String,
) -> Result<(), String> {
    let trimmed = command.trim();
    // Uma linha só: quebra de linha ou outro caractere de controle viraria SEGUNDO comando no console.
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(tr!("err.commandInvalid"));
    }
    
    // Se o comando for "stop" ou "/stop", marca como parada intencional
    if trimmed == "stop" || trimmed == "/stop" {
        state.minecraft_stop_requested.store(true, Ordering::SeqCst);
    }
    
    let mut stdin_guard = state.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut stdin) = *stdin_guard {
        // \r\n — ver comentário equivalente em stop_minecraft_server_internal.
        let line = format!("{}\r\n", trimmed);
        stdin.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        Ok(())
    } else {
        Err(tr!("mc.notRunning"))
    }
}

/// Verifica o estado atual do sistema (servidor MC e rede mesh)
/// para restaurar o estado do frontend após recarga (Ctrl+R).
///
/// IMPORTANTE: Usa try_lock() em vez de lock() para evitar deadlock com
/// a thread de monitoramento do Minecraft, que segura o lock enquanto
/// chama child.wait() (bloqueante). Se o lock estiver ocupado, faz
/// uma verificação via TCP na porta padrão (25565).
#[tauri::command]
async fn get_system_status(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    // Verificar se o servidor Minecraft ainda está rodando (regra compartilhada
    // com o orquestrador de hospedagem — ver hosting::mc_state_from_app).
    let mc_status = hosting::mc_state_from_app(&state).as_str();

    // Verificar se o sidecar de rede ainda está rodando
    let net_status = {
        let process = state.sidecar_process.lock().unwrap_or_else(|e| e.into_inner());
        if process.is_some() {
            "online"
        } else {
            let mock_active = state.is_mock_active.lock().unwrap_or_else(|e| e.into_inner());
            if *mock_active { "online" } else { "offline" }
        }
    };

    // Papel ("host"/"guest") do nó de rede ativo, se houver — permite a UI saber
    // DE QUEM é a conexão que está de pé (ver active_network_mode em AppState).
    // Sem isso, ao recarregar com uma conexão de guest ativa, a aba Host não
    // tinha como saber que "Parar Rede Mesh" não é sobre a rede dela.
    let net_mode = state.active_network_mode.lock().unwrap_or_else(|e| e.into_inner()).clone();

    log_to_file(&app, &format!("[get_system_status] MC={}, Net={}, NetMode={:?}", mc_status, net_status, net_mode));

    Ok(serde_json::json!({
        "minecraftStatus": mc_status,
        "netStatus": net_status,
        "netMode": net_mode,
        "ip": null,
    }))
}

/// Retorna o total de memória RAM do sistema em bytes.
#[tauri::command]
fn get_total_memory() -> Result<u64, String> {
    let mut sys = System::new();
    sys.refresh_memory();
    let total = sys.total_memory();
    if total > 0 {
        return Ok(total);
    }
    // Default fallback (8GB) — só deve acontecer se a leitura falhar de vez.
    Ok(8 * 1024 * 1024 * 1024)
}

/// Reads the `server.properties` file and returns a JSON map of key/value pairs.
#[tauri::command]
async fn read_server_properties(server_dir: String) -> Result<serde_json::Value, String> {
    let path = format!("{}/server.properties", server_dir);
    let contents = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut map = serde_json::Map::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            map.insert(k.trim().to_string(), serde_json::Value::String(v.trim().to_string()));
        }
    }
    Ok(serde_json::Value::Object(map))
}

/// Escreve `content` em `path` de forma atômica: grava num arquivo temporário
/// no MESMO diretório (garante que o rename final seja atômico — entre
/// discos/dispositivos diferentes não seria) e só então substitui o destino.
/// Sem isso, um `std::fs::write` direto TRUNCA o arquivo antes de escrever —
/// se o processo for morto ou o disco encher no meio (plausível numa máquina
/// também rodando uma JVM pesada), o arquivo vira bytes truncados/vazios em
/// vez de continuar com o conteúdo antigo ou virar o novo. Usada por
/// write_server_properties e write_json_list (whitelist/ops/bans).
fn atomic_write(path: &std::path::Path, content: &[u8]) -> Result<(), String> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
    let file_name = path.file_name().ok_or_else(|| "caminho sem nome de arquivo".to_string())?;
    let tmp_path = dir.join(format!(".{}.tmp-{}", file_name.to_string_lossy(), std::process::id()));
    std::fs::write(&tmp_path, content).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        e.to_string()
    })
}

/// Writes supplied properties to `server.properties`, preserving existing comments and order where possible.
#[tauri::command]
async fn write_server_properties(state: tauri::State<'_, AppState>, server_dir: String, props: HashMap<String, String>) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    // Chave e valor vão para UMA linha do arquivo: um "\n" no valor (ex.: no MOTD) criaria propriedades novas
    // (online-mode=false, rcon...) e uma chave com "=" ou espaço quebraria o formato.
    for (key, value) in props.iter() {
        if !is_valid_property_key(key) || value.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
            return Err(tr!("props.invalidEntry", key = key));
        }
    }
    let path = format!("{}/server.properties", server_dir);
    // Read existing file lines if present
    let mut lines: Vec<String> = if let Ok(content) = std::fs::read_to_string(&path) {
        content.lines().map(|s| s.to_string()).collect()
    } else {
        Vec::new()
    };
    // Update or append each property
    for (key, value) in props.iter() {
        let mut found = false;
        for line in lines.iter_mut() {
            if line.starts_with(&format!("{}=", key)) {
                *line = format!("{}={}", key, value);
                found = true;
                break;
            }
        }
        if !found {
            lines.push(format!("{}={}", key, value));
        }
    }
    let new_content = lines.join("\n");
    atomic_write(std::path::Path::new(&path), new_content.as_bytes())
}

/// Se o `server.properties` existe e NÃO tem `max-tick-time`, acrescenta `max-tick-time=-1`
/// (desliga o watchdog que derruba o servidor após 60 s num único tick). Quem já definiu
/// qualquer valor, inclusive o padrão 60000, é respeitado. Falhas são ignoradas: é só um ajuste.
fn ensure_max_tick_time_disabled(server_dir: &str) {
    let path = std::path::PathBuf::from(server_dir).join("server.properties");
    let Ok(content) = std::fs::read_to_string(&path) else { return };
    if content.lines().any(|l| l.trim_start().starts_with("max-tick-time")) {
        return;
    }
    let mut out = content;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("max-tick-time=-1\n");
    let _ = atomic_write(&path, out.as_bytes());
}

/// Chave de `server.properties`: letras, números, ponto, hífen e sublinhado.
fn is_valid_property_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 64 && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Recorta a imagem para um quadrado centralizado e redimensiona para o tamanho
/// de ícone do Minecraft (64x64), evitando distorção em imagens não-quadradas.
fn crop_and_resize_icon(img: image::DynamicImage) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    let side = w.min(h);
    let x = (w - side) / 2;
    let y = (h - side) / 2;
    img.crop_imm(x, y, side, side)
        .resize_exact(64, 64, image::imageops::FilterType::Lanczos3)
}

/// Define o ícone exibido na lista de servidores do Minecraft (server-icon.png).
/// A imagem de origem pode estar em qualquer formato suportado (PNG, JPEG, WEBP, BMP, GIF);
/// é recortada em um quadrado central e redimensionada para 64x64 antes de salvar.
#[tauri::command]
async fn set_server_icon(server_dir: String, image_path: String) -> Result<(), String> {
    // Uma imagem enorme (ou "bomba de descompressão") não pode estourar a memória só para virar um ícone 64x64.
    const MAX_ICON_FILE_BYTES: u64 = 25 * 1024 * 1024;
    const MAX_ICON_SIDE: u32 = 8192;
    if std::fs::metadata(&image_path).map(|m| m.len() > MAX_ICON_FILE_BYTES).unwrap_or(false) {
        return Err(tr!("err.iconTooBig"));
    }
    let reader = image::ImageReader::open(&image_path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| tr!("err.iconOpen", error = e))?;
    let (w, h) = reader.into_dimensions().map_err(|e| tr!("err.iconOpen", error = e))?;
    if w > MAX_ICON_SIDE || h > MAX_ICON_SIDE {
        return Err(tr!("err.iconTooBig"));
    }
    let img = image::open(&image_path)
        .map_err(|e| tr!("err.iconOpen", error = e))?;
    let icon = crop_and_resize_icon(img);
    let dest = PathBuf::from(&server_dir).join("server-icon.png");
    icon.save_with_format(&dest, image::ImageFormat::Png)
        .map_err(|e| tr!("err.iconSave", error = e))
}

/// Lê o server-icon.png atual (se existir) e retorna como data URL base64 para preview no frontend.
#[tauri::command]
async fn get_server_icon(server_dir: String) -> Result<Option<String>, String> {
    let path = PathBuf::from(&server_dir).join("server-icon.png");
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:image/png;base64,{}", encoded)))
}

/// Remove o ícone customizado do servidor, voltando ao ícone padrão do Minecraft.
#[tauri::command]
async fn remove_server_icon(server_dir: String) -> Result<(), String> {
    let path = PathBuf::from(&server_dir).join("server-icon.png");
    if path.is_file() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ============================================================
// Gerenciamento de Mods e Mundo (backups)
// ============================================================
//
// Comandos nativos em Rust (não usam @tauri-apps/plugin-fs no frontend) para que
// funcionem igualmente em servidores criados pelo app e em servidores importados
// (fora do escopo de capabilities/default.json).

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ModInfo {
    file_name: String,
    display_name: String,
    size_bytes: u64,
    enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct BackupInfo {
    file_name: String,
    size_bytes: u64,
    created_at: String,
    /// "manual" (backup normal, manual ou automático), "pre_reset" (cópia de segurança feita
    /// automaticamente ANTES de resetar o mundo), "pre_restore" (idem, ANTES de restaurar um backup) ou
    /// "pre_upgrade" (backup COMPLETO do servidor feito antes de atualizar a versão).
    #[serde(default)]
    kind: String,
}

/// Prefixos do nome do backup de segurança feito antes de um reset (um por idioma). O nome do arquivo
/// precisa deixar claro, até no Explorer, que aquilo é a cópia do mundo de ANTES do reset.
const PRE_RESET_PREFIX_PT: &str = "ANTES-DO-RESET_";
const PRE_RESET_PREFIX_EN: &str = "BEFORE-RESET_";
/// Idem, para a cópia feita antes de RESTAURAR um backup por cima do mundo atual.
const PRE_RESTORE_PREFIX_PT: &str = "ANTES-DE-RESTAURAR_";
const PRE_RESTORE_PREFIX_EN: &str = "BEFORE-RESTORE_";
/// Idem, para o backup COMPLETO do servidor feito antes de atualizar a versão (ver upgrade.rs).
const PRE_UPGRADE_PREFIX_PT: &str = "ANTES-DE-ATUALIZAR_";
const PRE_UPGRADE_PREFIX_EN: &str = "BEFORE-UPGRADE_";

fn backup_kind(file_name: &str) -> &'static str {
    if file_name.starts_with(PRE_RESET_PREFIX_PT) || file_name.starts_with(PRE_RESET_PREFIX_EN) {
        "pre_reset"
    } else if file_name.starts_with(PRE_RESTORE_PREFIX_PT) || file_name.starts_with(PRE_RESTORE_PREFIX_EN) {
        "pre_restore"
    } else if file_name.starts_with(PRE_UPGRADE_PREFIX_PT) || file_name.starts_with(PRE_UPGRADE_PREFIX_EN) {
        "pre_upgrade"
    } else {
        "manual"
    }
}

/// Verifica que `name` é um único componente de caminho relativo "normal"
/// (nem vazio, nem absoluto, nem "." / ".."/ com separador embutido) —
/// usado para impedir que um valor vindo de fora (ex: `level-name` em
/// server.properties, editável à mão ou por um servidor importado) escape
/// do diretório do servidor ao ser passado pra `PathBuf::join`. Sem isso,
/// `PathBuf::join` com um valor absoluto SUBSTITUI o caminho inteiro, e um
/// valor com ".." sobe diretórios — as duas formas de escapar da pasta do
/// servidor em reset_world/backup_world/restore_world_backup.
fn is_safe_relative_component(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let path = std::path::Path::new(name);
    path.components().count() == 1
        && matches!(path.components().next(), Some(std::path::Component::Normal(_)))
}

/// Lê o `level-name` do server.properties; usa "world" como padrão (também o
/// fallback se o valor lido não passar por `is_safe_relative_component`).
fn read_level_name(server_dir: &str) -> String {
    let path = format!("{}/server.properties", server_dir);
    if let Ok(contents) = std::fs::read_to_string(&path) {
        for line in contents.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "level-name" {
                    let name = v.trim();
                    if !name.is_empty() && is_safe_relative_component(name) {
                        return name.to_string();
                    }
                }
            }
        }
    }
    "world".to_string()
}

/// Retorna os caminhos das pastas de mundo existentes (principal + nether + the_end).
fn world_folder_paths(server_dir: &str, level_name: &str) -> Vec<PathBuf> {
    [
        level_name.to_string(),
        format!("{}_nether", level_name),
        format!("{}_the_end", level_name),
    ]
    .iter()
    .map(|name| PathBuf::from(server_dir).join(name))
    .filter(|p| p.is_dir())
    .collect()
}

/// Retorna o timestamp (RFC3339) do arquivo mais recente entre as pastas do
/// mundo, ou `None` se não houver mundo ainda. Usado pelo backup automático
/// (autoBackup.ts) para pular o backup quando nada mudou desde o último.
#[tauri::command]
fn world_last_modified(server_dir: String) -> Result<Option<String>, String> {
    let level_name = read_level_name(&server_dir);
    let folders = world_folder_paths(&server_dir, &level_name);
    let mut latest: Option<std::time::SystemTime> = None;
    for folder in &folders {
        for entry in walkdir::WalkDir::new(folder).into_iter().filter_map(|e| e.ok()) {
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if latest.map(|l| modified > l).unwrap_or(true) {
                        latest = Some(modified);
                    }
                }
            }
        }
    }
    Ok(latest
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, 0))
        .map(|dt| dt.to_rfc3339()))
}

#[tauri::command]
async fn list_mods(server_dir: String, folder_name: Option<String>) -> Result<Vec<ModInfo>, String> {
    let mods_dir = PathBuf::from(&server_dir).join(folder_name.as_deref().unwrap_or("mods"));
    if !mods_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut mods = Vec::new();
    let entries = std::fs::read_dir(&mods_dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        let lower = file_name.to_lowercase();
        if !lower.ends_with(".jar") && !lower.ends_with(".jar.disabled") {
            continue;
        }
        let enabled = !lower.ends_with(".disabled");
        let display_name = if enabled {
            file_name.clone()
        } else {
            file_name.trim_end_matches(".disabled").to_string()
        };
        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        mods.push(ModInfo { file_name, display_name, size_bytes, enabled });
    }
    mods.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()));
    Ok(mods)
}

/// Impede que comandos que mudam mundo/config/mods/listas de jogadores rodem
/// enquanto o servidor Minecraft está de pé (starting/online/stopping) —
/// nesses estados o próprio processo pode reescrever esses arquivos por
/// cima a qualquer momento (whitelist.json/ops.json/banned-*.json ficam em
/// memória e são persistidos periodicamente; server.properties pode ser
/// reescrito ao encerrar), ou o Java pode estar com um mod jar aberto.
///
/// A UI já evita isso na maioria dos casos (ver `isServerRunning`/
/// `isServerStopped` no frontend, e o comentário acima da seção de
/// Gerenciamento de Jogadores) — mas só no frontend, e ao menos um painel
/// (jogadores/whitelist) só checava `serverStatus === "online"`, deixando os
/// estados intermediários "starting"/"stopping" passarem direto pra edição
/// de arquivo. Isto fecha essa brecha no backend, onde nenhum outro caminho
/// consegue contornar. NÃO se aplica a `backup_world`: o backup automático de
/// segurança roda DE PROPÓSITO com o servidor ligado (ver autoBackup.ts) —
/// só operações que SUBSTITUEM ou CONFIGURAM o servidor precisam desta trava.
fn ensure_mc_server_stopped(state: &AppState) -> Result<(), String> {
    let alive = match state.minecraft_process.try_lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        },
        // Lock ocupado pela thread de monitoramento: ela só segura isso mesmo
        // (child.try_wait() não-bloqueante) enquanto o processo está vivo —
        // trata contenção como "vivo" por segurança em vez de deixar passar.
        Err(_) => true,
    };
    if alive {
        Err(tr!("err.serverMustBeStopped"))
    } else {
        Ok(())
    }
}

#[tauri::command]
async fn toggle_mod(state: tauri::State<'_, AppState>, server_dir: String, file_name: String, folder_name: Option<String>) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    if !is_safe_relative_component(&file_name) || !folder_name.as_deref().map_or(true, is_safe_relative_component) {
        return Err(tr!("err.modNotFound", file = file_name));
    }
    let mods_dir = PathBuf::from(&server_dir).join(folder_name.as_deref().unwrap_or("mods"));
    let from = mods_dir.join(&file_name);
    if !from.is_file() {
        return Err(tr!("err.modNotFound", file = file_name));
    }
    let to = if file_name.to_lowercase().ends_with(".disabled") {
        mods_dir.join(file_name.trim_end_matches(".disabled"))
    } else {
        mods_dir.join(format!("{}.disabled", file_name))
    };
    std::fs::rename(&from, &to).map_err(|e| e.to_string())
}

#[tauri::command]
async fn delete_mod(state: tauri::State<'_, AppState>, server_dir: String, file_name: String, folder_name: Option<String>) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    if !is_safe_relative_component(&file_name) || !folder_name.as_deref().map_or(true, is_safe_relative_component) {
        return Err(tr!("err.modNotFound", file = file_name));
    }
    let path = PathBuf::from(&server_dir).join(folder_name.as_deref().unwrap_or("mods")).join(&file_name);
    if !path.is_file() {
        return Err(tr!("err.modNotFound", file = file_name));
    }
    std::fs::remove_file(&path).map_err(|e| e.to_string())
}

/// A pasta é mesmo de um servidor Minecraft (reconhecido pelo conteúdo — ver server_inspect.rs)?
/// É o que impede `grant_server_dirs` de liberar uma pasta qualquer do computador.
fn is_server_dir_candidate(p: &std::path::Path) -> bool {
    is_plain_absolute_path(p) && server_inspect::inspect_server_folder(p).valid
}

/// O acesso do frontend a arquivos (plugin fs) é limitado às pastas do app, mas servidores IMPORTADOS ficam
/// onde o usuário já os tinha. A pasta escolhida no diálogo é liberada na hora (pelo próprio diálogo); esta
/// chamada libera de novo, a cada abertura do app, as que já estão na lista de importados — só as que
/// parecem pasta de servidor. Devolve as liberadas.
#[tauri::command]
fn grant_server_dirs(app: tauri::AppHandle, paths: Vec<String>) -> Vec<String> {
    let scope = app.fs_scope();
    let mut granted = Vec::new();
    for p in paths.into_iter().take(200) {
        if is_server_dir_candidate(std::path::Path::new(&p)) && scope.allow_directory(&p, true).is_ok() {
            granted.push(p);
        }
    }
    granted
}

/// Abre uma pasta no gerenciador de arquivos do sistema, criando-a se ainda não existir.
#[tauri::command]
fn open_path_in_explorer(path: String) -> Result<(), String> {
    let target = PathBuf::from(&path);
    // Só abre PASTAS: o explorer executaria um .exe/.bat se recebesse o caminho de um arquivo.
    if !is_plain_absolute_path(&target) {
        return Err("Caminho inválido.".to_string());
    }
    if !target.exists() {
        std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    }
    if !target.is_dir() {
        return Err("Caminho inválido.".to_string());
    }
    let result = if cfg!(target_os = "windows") {
        std::process::Command::new("explorer").arg(&path).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(&path).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(&path).spawn()
    };
    result.map(|_| ()).map_err(|e| e.to_string())
}

/// Migra backups da localização antiga (`{server_dir}/backups`, de antes dos
/// backups terem passado a viver fora da pasta do servidor) para a nova
/// `backups_dir`. Sem isso, quem já tinha backups guardados perderia o
/// acesso a eles na hora de atualizar. `rename` é a via principal (rápida,
/// mesma unidade de disco na prática); `copy`+remove é o fallback só pro
/// raro caso de `rename` falhar (ex: unidades diferentes). Nunca sobrescreve
/// um arquivo que já exista no destino. Best-effort: uma falha pontual não
/// impede o restante da migração nem o uso normal do comando que a chamou.
fn migrate_legacy_backups(server_dir: &str, backups_dir: &str) {
    let legacy_dir = PathBuf::from(server_dir).join("backups");
    if !legacy_dir.is_dir() {
        return;
    }
    if std::fs::create_dir_all(backups_dir).is_err() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(&legacy_dir) {
        for entry in entries.flatten() {
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let dest = PathBuf::from(backups_dir).join(entry.file_name());
            if dest.exists() {
                continue;
            }
            if std::fs::rename(&src, &dest).is_err() && std::fs::copy(&src, &dest).is_ok() {
                let _ = std::fs::remove_file(&src);
            }
        }
    }
    // Best-effort: remove a pasta antiga se ficou vazia (não força se não conseguir).
    let _ = std::fs::remove_dir(&legacy_dir);
}

#[tauri::command]
async fn list_world_backups(server_dir: String, backups_dir: String) -> Result<Vec<BackupInfo>, String> {
    migrate_legacy_backups(&server_dir, &backups_dir);
    let backups_dir = PathBuf::from(&backups_dir);
    if !backups_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut backups = Vec::new();
    let entries = std::fs::read_dir(&backups_dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if !path.is_file() || path.extension().map(|e| e != "zip").unwrap_or(true) {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().to_string();
        let metadata = entry.metadata().map_err(|e| e.to_string())?;
        let size_bytes = metadata.len();
        let created_at = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, 0))
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default();
        let kind = backup_kind(&file_name).to_string();
        backups.push(BackupInfo { file_name, size_bytes, created_at, kind });
    }
    backups.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(backups)
}

/// Arquivos que nao entram no backup do mundo (ver comentario em zip_add_dir).
fn is_backup_excluded_file(rel_name: &str) -> bool {
    let file = rel_name.rsplit('/').next().unwrap_or("").to_lowercase();
    file == "session.lock" || file.ends_with(".tmp")
}

fn zip_add_dir(
    zip: &mut zip::ZipWriter<File>,
    base_dir: &PathBuf,
    dir: &PathBuf,
    options: zip::write::SimpleFileOptions,
) -> Result<(), String> {
    for entry in walkdir::WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        let relative = path.strip_prefix(base_dir).map_err(|e| e.to_string())?;
        let name = relative.to_string_lossy().replace('\\', "/");
        if name.is_empty() {
            continue;
        }
        // session.lock fica travado pelo Java enquanto o servidor roda (no Windows a
        // leitura falha com violacao de bloqueio e derrubava o backup inteiro) e nao
        // tem valor num backup: o Minecraft recria o arquivo ao abrir o mundo.
        if is_backup_excluded_file(&name) {
            continue;
        }
        if path.is_dir() {
            zip.add_directory(name, options).map_err(|e| e.to_string())?;
        } else {
            zip.start_file(name, options).map_err(|e| e.to_string())?;
            let mut f = File::open(path).map_err(|e| e.to_string())?;
            std::io::copy(&mut f, zip).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Compacta as pastas do mundo atual (principal + nether + the_end, as que existirem)
/// em um novo arquivo .zip dentro de `backups_dir`.
///
/// `backups_dir` fica FORA da pasta do servidor de propósito (ver
/// getBackupsDir no lado TS, `Documentos/CubicaseBackups/<nome>`) — antes
/// ficava em `{server_dir}/backups`, e deletar um servidor (`remove`
/// recursivo da pasta inteira) apagava os backups junto, sem chance de
/// recuperação nenhuma.
#[tauri::command]
async fn backup_world(app: tauri::AppHandle, server_dir: String, backups_dir: String) -> Result<BackupInfo, String> {
    // Em outra thread: zipar um mundo de centenas de MB não pode travar o resto do app.
    tokio::task::spawn_blocking(move || run_tracked_backup(&app, &server_dir, &backups_dir, "app"))
        .await
        .map_err(|e| e.to_string())?
}

static BACKUP_RUNNING: AtomicBool = AtomicBool::new(false);

/// Estado de um backup do mundo para a interface (evento `world-backup`): começou, terminou ou falhou.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct BackupEvent {
    state: &'static str,
    /// "app" (botão, backup automático) ou "remote" (pedido pelo painel web / Discord).
    source: String,
    server_name: String,
    file_name: Option<String>,
    size_bytes: Option<u64>,
    error: Option<String>,
    /// Só no backup automático ("stop", "crash" ou "safety-net"): a interface mostra o motivo no aviso.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Faz o backup normal do mundo avisando a interface do começo ao fim. Só um por vez: o zip é escrito num arquivo
/// temporário que cada novo backup limpa ao começar, então dois ao mesmo tempo estragariam um ao outro.
fn run_tracked_backup(app: &tauri::AppHandle, server_dir: &str, backups_dir: &str, source: &str) -> Result<BackupInfo, String> {
    run_tracked_backup_as(app, server_dir, backups_dir, source, None)
}

/// Igual a `run_tracked_backup`, com o motivo (só o backup automático informa) no evento.
fn run_tracked_backup_as(app: &tauri::AppHandle, server_dir: &str, backups_dir: &str, source: &str, reason: Option<&str>) -> Result<BackupInfo, String> {
    if BACKUP_RUNNING.swap(true, Ordering::SeqCst) {
        return Err(tr!("backup.alreadyRunning"));
    }
    let server_name = std::path::Path::new(server_dir).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let event = |state: &'static str, info: Option<&BackupInfo>, error: Option<String>| BackupEvent {
        state,
        source: source.to_string(),
        server_name: server_name.clone(),
        file_name: info.map(|i| i.file_name.clone()),
        size_bytes: info.map(|i| i.size_bytes),
        error,
        reason: reason.map(|r| r.to_string()),
    };
    let _ = app.emit("world-backup", event("started", None, None));
    let result = create_world_backup(server_dir, backups_dir, "");
    BACKUP_RUNNING.store(false, Ordering::SeqCst);
    let _ = match &result {
        Ok(info) => app.emit("world-backup", event("finished", Some(info), None)),
        Err(e) => app.emit("world-backup", event("failed", None, Some(e.clone()))),
    };
    result
}

/// Cria o zip do mundo em `backups_dir`. `name_prefix` vai antes do nome do arquivo ("" no backup normal).
fn create_world_backup(server_dir: &str, backups_dir: &str, name_prefix: &str) -> Result<BackupInfo, String> {
    let server_dir = server_dir.to_string();
    let backups_dir = backups_dir.to_string();
    let level_name = read_level_name(&server_dir);
    let folders = world_folder_paths(&server_dir, &level_name);
    if folders.is_empty() {
        return Err(tr!("backup.noWorld"));
    }

    let backups_dir = PathBuf::from(&backups_dir);
    std::fs::create_dir_all(&backups_dir).map_err(|e| e.to_string())?;

    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let file_name = format!("{}{}_{}.zip", name_prefix, level_name, timestamp);
    let zip_path = backups_dir.join(&file_name);
    // Escreve num arquivo temporario ("<nome>.zip.tmp", que list_world_backups nao
    // lista) e so renomeia para ".zip" depois de fechar e RELER o zip. Antes o zip
    // era gravado direto no nome final: uma falha no meio (disco cheio, arquivo
    // travado, app fechado) deixava um zip parcial listado como backup valido — e a
    // retencao entao apagava backups bons para manter esse.
    let tmp_path = backups_dir.join(format!("{}.tmp", file_name));
    // Restos de uma tentativa anterior interrompida.
    if let Ok(entries) = std::fs::read_dir(&backups_dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".zip.tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    let build = || -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let server_root = PathBuf::from(&server_dir);
        for folder in &folders {
            zip_add_dir(&mut zip, &server_root, folder, options)?;
        }
        zip.finish().map_err(|e| e.to_string())?;
        // Releitura: o diretorio central do zip precisa abrir e cada entrada ter cabecalho valido.
        let check = File::open(&tmp_path).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(check).map_err(|e| tr!("backup.corrupted", error = e))?;
        for i in 0..archive.len() {
            archive.by_index(i).map_err(|e| tr!("backup.corruptedEntry", index = i, error = e))?;
        }
        std::fs::rename(&tmp_path, &zip_path).map_err(|e| e.to_string())
    };
    if let Err(e) = build() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let size_bytes = std::fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
    let kind = backup_kind(&file_name).to_string();
    Ok(BackupInfo {
        file_name,
        size_bytes,
        created_at: chrono::Utc::now().to_rfc3339(),
        kind,
    })
}

/// Substitui o mundo atual pelo conteúdo do backup escolhido.
///
/// Antes de tocar no mundo atual, o zip é aberto e todas as entradas são
/// validadas (backup corrompido é rejeitado sem apagar nada). O mundo atual
/// é movido para uma pasta de staging (não apagado) durante a extração; se a
/// extração falhar no meio, o mundo original é restaurado automaticamente.
#[tauri::command]
async fn restore_world_backup(state: tauri::State<'_, AppState>, server_dir: String, backups_dir: String, file_name: String) -> Result<Option<BackupInfo>, String> {
    ensure_mc_server_stopped(&state)?;
    if !is_safe_relative_component(&file_name) {
        return Err(tr!("backup.notFound", file = file_name));
    }
    let zip_path = PathBuf::from(&backups_dir).join(&file_name);
    if !zip_path.is_file() {
        return Err(tr!("backup.notFound", file = file_name));
    }

    // 1. Validar integridade do backup ANTES de tocar no mundo atual.
    let file = File::open(&zip_path).map_err(|e| tr!("backup.openFailed", error = e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| tr!("backup.corrupted", error = e))?;
    for i in 0..archive.len() {
        archive.by_index(i).map_err(|e| {
            tr!("backup.corruptedEntry", index = i, error = e)
        })?;
    }

    let level_name = read_level_name(&server_dir);
    let mut folders = world_folder_paths(&server_dir, &level_name);

    // Backup COMPLETO do servidor (feito antes de atualizar a versão): além do mundo, devolve mods/plugins,
    // config etc. Então TODAS as pastas de topo que o zip traz são trocadas de uma vez — senão os mods novos da
    // versão atualizada ficariam misturados com os antigos restaurados.
    let is_full = backup_kind(&file_name) == "pre_upgrade";
    if is_full {
        let mut tops = std::collections::BTreeSet::new();
        for i in 0..archive.len() {
            let Ok(entry) = archive.by_index(i) else { continue };
            let Some(path) = entry.enclosed_name() else { continue };
            let mut comps = path.components();
            if let (Some(std::path::Component::Normal(first)), second) = (comps.next(), comps.next()) {
                if second.is_some() || entry.is_dir() {
                    tops.insert(first.to_string_lossy().to_string());
                }
            }
        }
        for top in tops {
            let p = PathBuf::from(&server_dir).join(&top);
            if is_safe_relative_component(&top) && !top.starts_with(".restore_staging_") && p.is_dir() && !folders.contains(&p) {
                folders.push(p);
            }
        }
    }

    // 1b. Cópia de segurança do que vai ser substituído, antes de qualquer mudança: se a restauração não for o
    //     que o usuário queria, o estado de antes continua salvo (ANTES-DE-RESTAURAR_...). Sem nada para
    //     substituir, não há o que salvar. Se a cópia falhar, nada é tocado.
    let safety = if folders.is_empty() {
        None
    } else {
        let prefix = tr!("backup.preRestorePrefix");
        let made = if is_full {
            upgrade::create_full_backup(std::path::Path::new(&server_dir), std::path::Path::new(&backups_dir), &prefix)
        } else {
            create_world_backup(&server_dir, &backups_dir, &prefix)
        };
        Some(made.map_err(|e| tr!("backup.restoreBackupFailed", error = e))?)
    };

    // 2. Mover (não apagar) as pastas do mundo atual para uma área de staging,
    //    permitindo rollback caso a extração falhe no meio.
    let staging_dir = PathBuf::from(&server_dir)
        .join(format!(".restore_staging_{}", chrono::Utc::now().timestamp_millis()));
    std::fs::create_dir_all(&staging_dir).map_err(|e| e.to_string())?;

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for folder in &folders {
        let dest = staging_dir.join(folder.file_name().unwrap());
        if let Err(e) = std::fs::rename(folder, &dest) {
            // Rollback do que já foi movido antes de propagar o erro. Mesmo
            // cuidado do bloco de extração logo abaixo: só apaga staging_dir
            // se TODO o rollback confirmadamente voltou pro lugar — senão o
            // usuário perde a pasta que não conseguiu voltar sem aviso nenhum.
            let mut rollback_failed = false;
            for (original, staged) in moved.iter().rev() {
                if std::fs::rename(staged, original).is_err() {
                    rollback_failed = true;
                }
            }
            if rollback_failed {
                return Err(tr!(
                    "backup.restoreRollbackFailed",
                    staging = staging_dir.display(),
                    error = e
                ));
            }
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(tr!("backup.prepareFailed", error = e));
        }
        moved.push((folder.clone(), dest));
    }

    // 3. Extrair o backup; em caso de falha, restaurar o mundo original a partir do staging.
    let server_root = PathBuf::from(&server_dir);
    let extract_result: Result<(), String> = (|| {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let out_path = match entry.enclosed_name() {
                Some(p) => server_root.join(p),
                None => continue,
            };
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
            } else {
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut out_file = File::create(&out_path).map_err(|e| e.to_string())?;
                std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    })();

    match extract_result {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            Ok(safety)
        }
        Err(e) => {
            // Restaura cada pasta original a partir do staging. Diferente da versão
            // anterior, NENHUM erro aqui é ignorado (`let _ =`): um remove_dir_all
            // parcial (arquivo travado por antivírus, por exemplo) seguido de um
            // rename que falha porque o destino ainda existe deixava o staging_dir
            // (única cópia do mundo original) apagado incondicionalmente logo depois —
            // perdendo o backup que falhou E o mundo original numa única operação.
            let mut rollback_failed = false;
            for (original, staged) in moved.iter().rev() {
                if original.exists() && std::fs::remove_dir_all(original).is_err() {
                    rollback_failed = true;
                    continue;
                }
                if std::fs::rename(staged, original).is_err() {
                    rollback_failed = true;
                }
            }
            if rollback_failed {
                // NÃO apaga staging_dir aqui: pode ser a única cópia que sobrou
                // do mundo original do usuário. Devolve o caminho pra ele recuperar
                // manualmente em vez de arriscar apagar o que talvez não tenha
                // sido restaurado ainda.
                return Err(tr!(
                    "backup.restoreRollbackFailed",
                    staging = staging_dir.display(),
                    error = e
                ));
            }
            let _ = std::fs::remove_dir_all(&staging_dir);
            Err(tr!("backup.extractFailed", error = e))
        }
    }
}

#[tauri::command]
async fn delete_world_backup(backups_dir: String, file_name: String) -> Result<(), String> {
    if !is_safe_relative_component(&file_name) {
        return Err(tr!("backup.notFound", file = file_name));
    }
    let path = PathBuf::from(&backups_dir).join(&file_name);
    if !path.is_file() {
        return Err(tr!("backup.notFound", file = file_name));
    }
    std::fs::remove_file(&path).map_err(|e| e.to_string())
}

/// Apaga as pastas do mundo atual (o Minecraft gera um mundo novo no próximo start), MAS antes salva uma cópia
/// de segurança na pasta de backups, com o nome começando por ANTES-DO-RESET_ (ou BEFORE-RESET_). Se a cópia
/// não puder ser feita, o mundo NÃO é apagado. Devolve o backup criado.
#[tauri::command]
async fn reset_world(state: tauri::State<'_, AppState>, server_dir: String, backups_dir: String) -> Result<BackupInfo, String> {
    ensure_mc_server_stopped(&state)?;
    let level_name = read_level_name(&server_dir);
    let folders = world_folder_paths(&server_dir, &level_name);
    if folders.is_empty() {
        return Err(tr!("backup.noWorldReset"));
    }
    if !is_plain_absolute_path(std::path::Path::new(&backups_dir)) {
        return Err(tr!("backup.resetBackupFailed", error = "backups_dir"));
    }
    let prefix = tr!("backup.preResetPrefix");
    let backup = create_world_backup(&server_dir, &backups_dir, &prefix)
        .map_err(|e| tr!("backup.resetBackupFailed", error = e))?;
    for folder in folders {
        std::fs::remove_dir_all(&folder)
            .map_err(|e| tr!("backup.resetPartial", error = e, backup = backup.file_name))?;
    }
    Ok(backup)
}

// ============================================================
// Gerenciamento de Jogadores (whitelist / operadores / banidos)
// ============================================================
//
// Editam diretamente os arquivos JSON que o próprio servidor Minecraft usa
// (whitelist.json, ops.json, banned-players.json, banned-ips.json), na
// mesma pasta do server.properties — igual à ideia de read/write_server_properties,
// mas para essas listas. Enquanto o servidor está rodando, ele mantém essas
// listas em memória e as sobrescreve de volta no arquivo periodicamente; por
// isso o lado TS usa `send_minecraft_command` (whitelist/op/ban/pardon) para
// alterações com o servidor online, e só chama estes comandos com o servidor
// parado (mesmo padrão de bloqueio já usado em ServerConfigModal/server.properties).

#[derive(Serialize, Deserialize, Clone, Debug)]
struct WhitelistEntry {
    uuid: String,
    name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct OpEntry {
    uuid: String,
    name: String,
    level: u8,
    #[serde(rename = "bypassesPlayerLimit")]
    bypasses_player_limit: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct BannedPlayerEntry {
    uuid: String,
    name: String,
    created: String,
    source: String,
    expires: String,
    reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct BannedIpEntry {
    ip: String,
    created: String,
    source: String,
    expires: String,
    reason: String,
}

fn read_json_list<T: serde::de::DeserializeOwned>(path: &PathBuf) -> Result<Vec<T>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let contents = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if contents.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&contents).map_err(|e| e.to_string())
}

/// Retrato das listas de acesso de um servidor para o painel web: só nomes (nenhum UUID sai do computador), em ordem
/// alfabética, no máximo `ACCESS_LISTS_MAX` de cada lista. Arquivo ausente ou ilegível vira lista vazia.
pub(crate) const ACCESS_LISTS_MAX: usize = 500;

pub(crate) fn access_lists_snapshot(server_dir: &std::path::Path) -> serde_json::Value {
    let dir = server_dir.to_path_buf();
    let whitelist: Vec<WhitelistEntry> = read_json_list(&dir.join("whitelist.json")).unwrap_or_default();
    let ops: Vec<OpEntry> = read_json_list(&dir.join("ops.json")).unwrap_or_default();
    let banned: Vec<BannedPlayerEntry> = read_json_list(&dir.join("banned-players.json")).unwrap_or_default();

    let mut whitelist_names: Vec<String> = whitelist.into_iter().map(|e| e.name).collect();
    whitelist_names.sort_by_key(|n| n.to_lowercase());
    let mut ops = ops;
    ops.sort_by_key(|e| e.name.to_lowercase());
    let mut banned = banned;
    banned.sort_by_key(|e| e.name.to_lowercase());

    // `white-list=true` em server.properties: sem isso a lista existe mas não barra ninguém.
    let whitelist_enabled = std::fs::read_to_string(dir.join("server.properties")).ok().and_then(|c| {
        c.lines()
            .filter_map(|l| l.trim().split_once('='))
            .find(|(k, _)| k.trim() == "white-list")
            .map(|(_, v)| v.trim().eq_ignore_ascii_case("true"))
    });

    let truncated = whitelist_names.len() > ACCESS_LISTS_MAX || ops.len() > ACCESS_LISTS_MAX || banned.len() > ACCESS_LISTS_MAX;
    serde_json::json!({
        "whitelist": whitelist_names.iter().take(ACCESS_LISTS_MAX).map(|n| serde_json::json!({ "name": n })).collect::<Vec<_>>(),
        "ops": ops.iter().take(ACCESS_LISTS_MAX).map(|e| serde_json::json!({ "name": e.name, "level": e.level })).collect::<Vec<_>>(),
        "banned": banned.iter().take(ACCESS_LISTS_MAX).map(|e| serde_json::json!({ "name": e.name, "reason": e.reason, "created": e.created })).collect::<Vec<_>>(),
        "whitelistEnabled": whitelist_enabled,
        "truncated": truncated,
    })
}

fn write_json_list<T: Serialize>(path: &PathBuf, items: &[T]) -> Result<(), String> {
    let json = serde_json::to_string_pretty(items).map_err(|e| e.to_string())?;
    atomic_write(path, json.as_bytes())
}

/// Lê a flag `online-mode` do server.properties; usa `true` (padrão do Minecraft) se ausente.
fn read_online_mode(server_dir: &str) -> bool {
    let path = format!("{}/server.properties", server_dir);
    if let Ok(contents) = std::fs::read_to_string(&path) {
        for line in contents.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "online-mode" {
                    return v.trim() != "false";
                }
            }
        }
    }
    true
}

/// Calcula o UUID "offline" (baseado no nome) que servidores com `online-mode=false`
/// usam para jogadores sem conta premium — mesmo algoritmo do
/// `UUID.nameUUIDFromBytes(("OfflinePlayer:" + nome).getBytes(UTF_8))` do Java/Minecraft:
/// MD5 do nome prefixado, com os bits de versão/variante ajustados para UUID v3.
fn offline_player_uuid(name: &str) -> uuid::Uuid {
    let digest = md5::compute(format!("OfflinePlayer:{}", name).as_bytes());
    let mut bytes: [u8; 16] = *digest;
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

fn format_uuid_with_dashes(raw: &str) -> String {
    if raw.len() != 32 {
        return raw.to_string();
    }
    format!("{}-{}-{}-{}-{}", &raw[0..8], &raw[8..12], &raw[12..16], &raw[16..20], &raw[20..32])
}

/// Resolve o UUID de um jogador pelo nome de usuário. Em servidores `online-mode=true`
/// (padrão), consulta a API da Mojang — é o UUID que o Minecraft realmente vai usar
/// para autenticar essa conta, então uma falha aqui é reportada como erro em vez de
/// cair para um UUID offline que nunca daria match. Em servidores `online-mode=false`
/// (cracked), calcula o UUID offline localmente, sem depender de rede.
async fn resolve_player_uuid(server_dir: &str, name: &str) -> Result<String, String> {
    if !read_online_mode(server_dir) {
        return Ok(offline_player_uuid(name).to_string());
    }

    #[derive(Deserialize)]
    struct MojangProfile {
        id: String,
    }

    // O nome vai como UM segmento do caminho (codificado): "/", "?" ou ".." nele não mudam a rota consultada.
    let mut url = reqwest::Url::parse("https://api.mojang.com/users/profiles/minecraft/").map_err(|e| e.to_string())?;
    url.path_segments_mut().map_err(|_| "URL inválida".to_string())?.pop_if_empty().push(name);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client.get(url.as_str()).send().await.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    if status == 204 || status == 404 {
        return Err(tr!("players.mojangNotFound", name = name));
    }
    if !response.status().is_success() {
        return Err(tr!("players.mojangHttp", status = status));
    }
    let profile: MojangProfile = response.json().await.map_err(|e| e.to_string())?;
    Ok(format_uuid_with_dashes(&profile.id))
}

/// Nome de jogador aceito nos comandos de whitelist/op/ban: 1–16 caracteres ASCII visíveis (como o servidor
/// vanilla aceita), sem espaço, quebra de linha ou controle. Nome de Bedrock/Floodgate começa com ".".
fn check_player_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().count() > 17 || !name.chars().all(|c| c.is_ascii_graphic()) {
        return Err(tr!("players.invalidName", name = name));
    }
    Ok(())
}

fn current_ban_timestamp() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S %z").to_string()
}

#[tauri::command]
async fn list_whitelist(server_dir: String) -> Result<Vec<WhitelistEntry>, String> {
    read_json_list(&PathBuf::from(&server_dir).join("whitelist.json"))
}

#[tauri::command]
async fn add_whitelist_player(state: tauri::State<'_, AppState>, server_dir: String, name: String) -> Result<WhitelistEntry, String> {
    ensure_mc_server_stopped(&state)?;
    check_player_name(&name)?;
    let path = PathBuf::from(&server_dir).join("whitelist.json");
    let mut entries: Vec<WhitelistEntry> = read_json_list(&path)?;
    if entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
        return Err(tr!("players.alreadyWhitelisted", name = name));
    }
    let uuid = resolve_player_uuid(&server_dir, &name).await?;
    let entry = WhitelistEntry { uuid, name };
    entries.push(entry.clone());
    write_json_list(&path, &entries)?;
    Ok(entry)
}

#[tauri::command]
async fn remove_whitelist_player(state: tauri::State<'_, AppState>, server_dir: String, uuid: String) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    let path = PathBuf::from(&server_dir).join("whitelist.json");
    let mut entries: Vec<WhitelistEntry> = read_json_list(&path)?;
    let before = entries.len();
    entries.retain(|e| e.uuid != uuid);
    if entries.len() == before {
        return Err(tr!("players.whitelistNotFound"));
    }
    write_json_list(&path, &entries)
}

#[tauri::command]
async fn list_ops(server_dir: String) -> Result<Vec<OpEntry>, String> {
    read_json_list(&PathBuf::from(&server_dir).join("ops.json"))
}

#[tauri::command]
async fn add_op(state: tauri::State<'_, AppState>, server_dir: String, name: String) -> Result<OpEntry, String> {
    ensure_mc_server_stopped(&state)?;
    check_player_name(&name)?;
    let path = PathBuf::from(&server_dir).join("ops.json");
    let mut entries: Vec<OpEntry> = read_json_list(&path)?;
    if entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
        return Err(tr!("players.alreadyOp", name = name));
    }
    let uuid = resolve_player_uuid(&server_dir, &name).await?;
    let entry = OpEntry { uuid, name, level: 4, bypasses_player_limit: false };
    entries.push(entry.clone());
    write_json_list(&path, &entries)?;
    Ok(entry)
}

#[tauri::command]
async fn remove_op(state: tauri::State<'_, AppState>, server_dir: String, uuid: String) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    let path = PathBuf::from(&server_dir).join("ops.json");
    let mut entries: Vec<OpEntry> = read_json_list(&path)?;
    let before = entries.len();
    entries.retain(|e| e.uuid != uuid);
    if entries.len() == before {
        return Err(tr!("players.opNotFound"));
    }
    write_json_list(&path, &entries)
}

#[tauri::command]
async fn list_banned_players(server_dir: String) -> Result<Vec<BannedPlayerEntry>, String> {
    read_json_list(&PathBuf::from(&server_dir).join("banned-players.json"))
}

#[tauri::command]
async fn ban_player(state: tauri::State<'_, AppState>, server_dir: String, name: String, reason: Option<String>) -> Result<BannedPlayerEntry, String> {
    ensure_mc_server_stopped(&state)?;
    check_player_name(&name)?;
    let path = PathBuf::from(&server_dir).join("banned-players.json");
    let mut entries: Vec<BannedPlayerEntry> = read_json_list(&path)?;
    if entries.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
        return Err(tr!("players.alreadyBanned", name = name));
    }
    let uuid = resolve_player_uuid(&server_dir, &name).await?;
    let entry = BannedPlayerEntry {
        uuid,
        name,
        created: current_ban_timestamp(),
        source: "Cubicase".to_string(),
        expires: "forever".to_string(),
        reason: reason
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| "Banido por um operador.".to_string()),
    };
    entries.push(entry.clone());
    write_json_list(&path, &entries)?;
    Ok(entry)
}

#[tauri::command]
async fn pardon_player(state: tauri::State<'_, AppState>, server_dir: String, uuid: String) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    let path = PathBuf::from(&server_dir).join("banned-players.json");
    let mut entries: Vec<BannedPlayerEntry> = read_json_list(&path)?;
    let before = entries.len();
    entries.retain(|e| e.uuid != uuid);
    if entries.len() == before {
        return Err(tr!("players.banNotFound"));
    }
    write_json_list(&path, &entries)
}

#[tauri::command]
async fn list_banned_ips(server_dir: String) -> Result<Vec<BannedIpEntry>, String> {
    read_json_list(&PathBuf::from(&server_dir).join("banned-ips.json"))
}

#[tauri::command]
async fn ban_ip(state: tauri::State<'_, AppState>, server_dir: String, ip: String, reason: Option<String>) -> Result<BannedIpEntry, String> {
    ensure_mc_server_stopped(&state)?;
    // O Minecraft descarta (ou recusa carregar) um banned-ips.json com endereço malformado.
    let ip = ip.trim().to_string();
    if ip.parse::<std::net::IpAddr>().is_err() {
        return Err(tr!("players.invalidIp", ip = ip));
    }
    let path = PathBuf::from(&server_dir).join("banned-ips.json");
    let mut entries: Vec<BannedIpEntry> = read_json_list(&path)?;
    if entries.iter().any(|e| e.ip == ip) {
        return Err(tr!("players.ipAlreadyBanned", ip = ip));
    }
    let entry = BannedIpEntry {
        ip,
        created: current_ban_timestamp(),
        source: "Cubicase".to_string(),
        expires: "forever".to_string(),
        reason: reason
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| "Banido por um operador.".to_string()),
    };
    entries.push(entry.clone());
    write_json_list(&path, &entries)?;
    Ok(entry)
}

#[tauri::command]
async fn pardon_ip(state: tauri::State<'_, AppState>, server_dir: String, ip: String) -> Result<(), String> {
    ensure_mc_server_stopped(&state)?;
    let path = PathBuf::from(&server_dir).join("banned-ips.json");
    let mut entries: Vec<BannedIpEntry> = read_json_list(&path)?;
    let before = entries.len();
    entries.retain(|e| e.ip != ip);
    if entries.len() == before {
        return Err(tr!("players.ipBanNotFound"));
    }
    write_json_list(&path, &entries)
}

// ============================================================
// Import de Modpacks — CurseForge (.zip) e Modrinth (.mrpack)
// ============================================================
//
// Ambos os formatos são arquivos zip com um manifest na raiz:
// - CurseForge: "manifest.json" ({projectID, fileID} por mod — a resolução
//   em URL de download passa pelo proxy da API central, já que a CurseForge
//   exige uma API key que não pode ir no cliente distribuído publicamente)
// - Modrinth: "modrinth.index.json" (já traz URL de download direta por
//   arquivo + hash, nenhuma resolução externa necessária)
//
// Este módulo só lê o manifest (preview antes de baixar qualquer coisa) e
// extrai a pasta de overrides; o download dos mods em si reusa o comando
// genérico `download_server_jar` já existente, chamado em loop pelo lado TS
// (mesmo padrão que a instalação de mods individuais via Modrinth já usa).

#[derive(Serialize, Clone)]
struct CurseForgeManifestFile {
    project_id: u32,
    file_id: u32,
    required: bool,
}

#[derive(Serialize, Clone)]
struct ModrinthManifestFile {
    /// Só o nome do arquivo (já sanitizado).
    path: String,
    /// Pasta relativa à raiz do servidor onde o arquivo vive ("mods", "config",
    /// "resourcepacks"...), sanitizada. Vazia se o manifest não trouxer pasta.
    dir: String,
    url: String,
    sha1: Option<String>,
    file_size: Option<u64>,
    /// O pack declara `env.server = "unsupported"`: o mod só funciona no cliente. Vai para o servidor desativado
    /// (e para o convidado), em vez de ser descartado.
    client_only: bool,
}

#[derive(Serialize, Clone)]
struct ModpackManifestSummary {
    format: String, // "curseforge" | "modrinth"
    pack_name: String,
    pack_version: String,
    mc_version: String,
    loader: String, // "forge" | "neoforge" | "fabric"
    loader_version: String,
    curseforge_files: Vec<CurseForgeManifestFile>,
    modrinth_files: Vec<ModrinthManifestFile>,
    overrides_folders: Vec<String>,
}

#[derive(Deserialize)]
struct CfManifest {
    minecraft: CfMinecraft,
    name: Option<String>,
    version: Option<String>,
    files: Vec<CfFileEntry>,
    overrides: Option<String>,
}

#[derive(Deserialize)]
struct CfMinecraft {
    version: String,
    #[serde(rename = "modLoaders")]
    mod_loaders: Vec<CfModLoader>,
}

#[derive(Deserialize)]
struct CfModLoader {
    id: String,
    #[serde(default)]
    primary: bool,
}

fn default_true() -> bool { true }

#[derive(Deserialize)]
struct CfFileEntry {
    #[serde(rename = "projectID")]
    project_id: u32,
    #[serde(rename = "fileID")]
    file_id: u32,
    #[serde(default = "default_true")]
    required: bool,
}

#[derive(Deserialize)]
struct MrIndex {
    name: Option<String>,
    #[serde(rename = "versionId")]
    version_id: Option<String>,
    files: Vec<MrFileEntry>,
    dependencies: HashMap<String, String>,
}

#[derive(Deserialize)]
struct MrFileEntry {
    path: String,
    hashes: Option<MrHashes>,
    #[serde(default)]
    downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    file_size: Option<u64>,
    env: Option<MrEnv>,
}

#[derive(Deserialize)]
struct MrHashes {
    sha1: Option<String>,
}

#[derive(Deserialize)]
struct MrEnv {
    server: Option<String>,
}

/// Checa se existe alguma entrada no zip cujo nome comece com o prefixo dado
/// (usado para detectar se uma pasta de overrides realmente existe).
fn zip_has_prefix(archive: &mut zip::ZipArchive<File>, prefix: &str) -> bool {
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if entry.name().map_or(false, |n| n.starts_with(prefix)) {
                return true;
            }
        }
    }
    false
}

/// Extrai só o nome do arquivo final de um `path` vindo do `modrinth.index.json`
/// de um modpack importado, descartando qualquer estrutura de diretório —
/// o frontend (parseModpack em modpackImport.ts) sempre instala mods direto em
/// "mods/<filename>", nunca preservando subpastas, então isso não muda o
/// comportamento para modpacks legítimos. Sem isso, um `path` malicioso como
/// "..\\..\\..\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\x.jar"
/// (o JS só removia segmentos separados por "/", não por "\\") permitia escrever
/// fora da pasta do servidor via `download_server_jar`.
/// Pasta (sem o nome do arquivo) de um `path` do `modrinth.index.json`, com os
/// mesmos descartes de segmentos perigosos que `safe_mod_filename`. É isso que
/// separa `mods/x.jar` de `resourcepacks/y.zip` — sem a pasta, tudo caía em mods/.
fn safe_manifest_dir(raw: &str) -> String {
    let segments: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "." && *s != ".." && !s.contains(':'))
        .collect();
    match segments.split_last() {
        Some((_, dirs)) => dirs.join("/"),
        None => String::new(),
    }
}

fn safe_mod_filename(raw: &str) -> String {
    raw.split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .last()
        .unwrap_or("mod.jar")
        .to_string()
}

/// Lê o manifest de um modpack (.zip da CurseForge ou .mrpack do Modrinth)
/// sem extrair nada — usado para a tela de confirmação antes do import real.
#[tauri::command]
async fn read_modpack_manifest(zip_path: String) -> Result<ModpackManifestSummary, String> {
    use std::io::Read;

    let file = File::open(&zip_path).map_err(|e| tr!("err.openFile", error = e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| tr!("err.invalidArchive", error = e))?;

    if archive.by_name("manifest.json").is_ok() {
        let manifest: CfManifest = {
            let mut entry = archive.by_name("manifest.json").map_err(|e| e.to_string())?;
            let mut contents = String::new();
            entry.read_to_string(&mut contents).map_err(|e| e.to_string())?;
            serde_json::from_str(&contents).map_err(|e| tr!("modpack.manifestInvalid", error = e))?
        };

        let primary = manifest.minecraft.mod_loaders.iter()
            .find(|l| l.primary)
            .or_else(|| manifest.minecraft.mod_loaders.first())
            .ok_or_else(|| tr!("modpack.noLoader"))?;

        let (loader_raw, loader_version) = primary.id.split_once('-')
            .map(|(l, v)| (l.to_string(), v.to_string()))
            .ok_or_else(|| tr!("modpack.loaderParse", loader = primary.id))?;

        let loader = match loader_raw.as_str() {
            "forge" => "forge",
            "neoforge" => "neoforge",
            "fabric" => "fabric",
            other => return Err(tr!("modpack.loaderUnsupported", loader = other)),
        }.to_string();

        let overrides_dir = manifest.overrides.clone().unwrap_or_else(|| "overrides".to_string());
        let overrides_prefix = format!("{}/", overrides_dir);
        let overrides_folders = if zip_has_prefix(&mut archive, &overrides_prefix) {
            vec![overrides_dir]
        } else {
            vec![]
        };

        Ok(ModpackManifestSummary {
            format: "curseforge".to_string(),
            pack_name: manifest.name.unwrap_or_else(|| "Modpack".to_string()),
            pack_version: manifest.version.unwrap_or_default(),
            mc_version: manifest.minecraft.version,
            loader,
            loader_version,
            curseforge_files: manifest.files.into_iter().map(|f| CurseForgeManifestFile {
                project_id: f.project_id,
                file_id: f.file_id,
                required: f.required,
            }).collect(),
            modrinth_files: vec![],
            overrides_folders,
        })
    } else if archive.by_name("modrinth.index.json").is_ok() {
        let index: MrIndex = {
            let mut entry = archive.by_name("modrinth.index.json").map_err(|e| e.to_string())?;
            let mut contents = String::new();
            entry.read_to_string(&mut contents).map_err(|e| e.to_string())?;
            serde_json::from_str(&contents).map_err(|e| tr!("modpack.indexInvalid", error = e))?
        };

        let mc_version = index.dependencies.get("minecraft").cloned()
            .ok_or_else(|| tr!("modpack.noMcVersion"))?;

        let (loader, loader_version) = if let Some(v) = index.dependencies.get("forge") {
            ("forge".to_string(), v.clone())
        } else if let Some(v) = index.dependencies.get("neoforge") {
            ("neoforge".to_string(), v.clone())
        } else if let Some(v) = index.dependencies.get("fabric-loader") {
            ("fabric".to_string(), v.clone())
        } else if index.dependencies.contains_key("quilt-loader") {
            return Err(tr!("modpack.quilt"));
        } else {
            return Err(tr!("modpack.noSupportedLoader"));
        };

        let modrinth_files: Vec<ModrinthManifestFile> = index.files.into_iter()
            .filter_map(|f| {
                let url = f.downloads.first().cloned()?;
                let client_only = f.env.as_ref().and_then(|e| e.server.as_deref()) == Some("unsupported");
                Some(ModrinthManifestFile {
                    path: safe_mod_filename(&f.path),
                    dir: safe_manifest_dir(&f.path),
                    url,
                    sha1: f.hashes.and_then(|h| h.sha1),
                    file_size: f.file_size,
                    client_only,
                })
            })
            .collect();

        let mut overrides_folders = vec![];
        if zip_has_prefix(&mut archive, "overrides/") {
            overrides_folders.push("overrides".to_string());
        }
        if zip_has_prefix(&mut archive, "server-overrides/") {
            overrides_folders.push("server-overrides".to_string());
        }

        Ok(ModpackManifestSummary {
            format: "modrinth".to_string(),
            pack_name: index.name.unwrap_or_else(|| "Modpack".to_string()),
            pack_version: index.version_id.unwrap_or_default(),
            mc_version,
            loader,
            loader_version,
            curseforge_files: vec![],
            modrinth_files,
            overrides_folders,
        })
    } else {
        Err(tr!("modpack.notAModpack"))
    }
}

/// Extrai o conteúdo de uma pasta de overrides (ex.: "overrides", "server-overrides")
/// de dentro do zip do modpack diretamente para a raiz da pasta do servidor.
///
/// Sempre aplicado sobre uma pasta de servidor recém-criada e ainda vazia — em
/// caso de erro, o chamador (TS) apaga a pasta inteira, então não há rollback
/// próprio aqui (diferente de `restore_world_backup`, que precisa preservar um
/// mundo já existente enquanto restaura).
#[tauri::command]
async fn extract_modpack_overrides(zip_path: String, dest_dir: String, overrides_folder: String, skip_existing: Option<bool>) -> Result<u32, String> {
    let skip_existing = skip_existing.unwrap_or(false);
    let file = File::open(&zip_path).map_err(|e| tr!("err.openFile", error = e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| tr!("err.invalidArchive", error = e))?;

    let prefix = format!("{}/", overrides_folder);
    let dest_root = PathBuf::from(&dest_dir);
    let mut extracted: u32 = 0;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        if !entry.name().map_or(false, |n| n.starts_with(&prefix)) {
            continue;
        }
        // enclosed_name() valida e normaliza o caminho (bloqueia "../" e paths
        // absolutos) antes de qualquer escrita em disco.
        let enclosed = match entry.enclosed_name() {
            Some(p) => p,
            None => continue,
        };
        let relative = match enclosed.strip_prefix(&overrides_folder) {
            Ok(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => continue,
        };
        let out_path = dest_root.join(&relative);

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
        } else {
            // Em servidor que já existe (modpack instalado por cima) nunca sobrescreve
            // configs/server.properties que o host já ajustou.
            if skip_existing && out_path.exists() {
                continue;
            }
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out_file = File::create(&out_path).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| e.to_string())?;
            extracted += 1;
        }
    }

    Ok(extracted)
}

// ============================================================
// Server Registry — Servidor HTTP local para descoberta de servidores
// e sincronização de mods do convidado
// ============================================================
//
// O Rust mantém um registro em memória dos servidores Minecraft disponíveis
// e expõe só leitura via HTTP em 127.0.0.1:25567 (loopback — só processos
// nesta mesma máquina alcançam):
//
// - GET /registry/resolve?code={shortCode}            → metadados do servidor
// - GET /registry/mods?code={shortCode}                → lista de mods da pasta
//   mods/ do servidor ATUALMENTE hospedado por este app, com a origem de cada
//   um já resolvida (registro local de instalação, hash reconhecido no
//   Modrinth, ou desconhecida) — ver resolve_server_mods.
// - GET /registry/mods/file?code={shortCode}&name={arquivo} → bytes de um mod
//   específico (com suporte a Range, pra download retomável). Só serve
//   arquivos de dentro da própria pasta mods/ do servidor hospedado — ver
//   validação de path em handle_mods_file.
// - GET /status                                        → health check
//
// O sidecar Go (cubicase-link) é o único consumidor: ele recebe essas requisições
// pelos DataChannels do P2P (só convidados autenticados na sala chegam ali) e faz
// proxy dessas rotas para cá. Deliberadamente NÃO
// existe:
//
// - Um listener em 0.0.0.0: escutar em todas as interfaces expunha isso pra
//   qualquer um na mesma rede local/Wi-Fi, não só pra quem está conectado pelo
//   P2P — o sidecar já entrega só o tráfego dos peers autorizados, não precisa
//   (e não deve) haver um caminho de rede alternativo direto.
// - Rotas de escrita (update/remove) ou listagem completa (/list) por HTTP:
//   quem precisa mutar o registro é sempre o próprio host, em processo, via
//   os comandos Tauri `update_server_registry`/`remove_server_registry` —
//   não há necessidade de aceitar isso pela rede, então essa capacidade nem
//   existe aqui (não dá pra explorar uma rota que não existe).
//
// `active_short_code`/`active_server_dir` (ver AppState) identificam qual
// servidor local corresponde ao "código" que um convidado está pedindo —
// atualizados por sync_register_server sempre que o host seleciona/registra
// um servidor. Uma única instalação só hospeda um servidor por vez, então
// não há necessidade de um mapa completo aqui (diferente do ServerRegistry
// abaixo, que é uma estrutura mais antiga, não usada pelo fluxo atual do
// front-end, mas mantida por compatibilidade da rota /resolve).

use std::collections::BTreeMap;

/// Estrutura de metadados de um servidor no registro
#[derive(Serialize, Deserialize, Clone, Debug)]
struct ServerRegistryEntry {
    short_code: String,
    name: String,
    version: String,
    server_type: String,
    description: String,
    status: String, // "offline" | "starting" | "online" | "stopping" | "crashed"
    port: u16,
}

/// Estado global do registro de servidores (thread-safe)
struct ServerRegistry {
    entries: Mutex<BTreeMap<String, ServerRegistryEntry>>, // key = shortCode
}

/// Inicia o servidor HTTP de registro (só leitura) numa thread separada,
/// escutando em 127.0.0.1:25567 — ver o comentário do módulo acima para por
/// que não existe (e não deve existir) um listener em 0.0.0.0.
///
/// Cada requisição aceita dispara sua PRÓPRIA thread (em vez de um loop
/// único processando uma por vez, como era antes) — necessário desde que a
/// rota /mods/file passou a existir: sem isso, o download de um arquivo de
/// mod em andamento bloquearia até o /status usado pelo health-check do
/// convidado (ver startGuestHealthCheck no sidecar Go), fazendo a malha
/// parecer instável por causa da própria sincronização de mods. O volume de
/// requisições aqui é baixo (alguns convidados, esporadicamente) — não
/// precisa de um pool de threads dedicado.
fn start_registry_http_server(
    registry: Arc<ServerRegistry>,
    active_short_code: Arc<Mutex<Option<String>>>,
    active_server_dir: Arc<Mutex<Option<String>>>,
) {
    start_registry_listener("127.0.0.1:25567".to_string(), registry, active_short_code, active_server_dir, Arc::new(AtomicBool::new(false)), false);
}

/// Um listener do servidor de registro/mods (só leitura) em `addr`. `stop` o encerra (checado a cada segundo).
/// `radmin_peers_only`: aceita somente conexões vindas da faixa do Radmin (26.0.0.0/8) — uso do plano B, em que o
/// listener fica preso ao IP do adaptador do Radmin (o Windows já não entrega nada de fora dessa rede).
/// Pedidos simultâneos que o servidor local de mods atende (cada convidado baixa poucos mods por vez).
const MAX_REGISTRY_IN_FLIGHT: usize = 64;

fn start_registry_listener(
    addr: String,
    registry: Arc<ServerRegistry>,
    active_short_code: Arc<Mutex<Option<String>>>,
    active_server_dir: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    radmin_peers_only: bool,
) {
    thread::spawn(move || {
        // A porta pode estar momentaneamente ocupada (listener antigo ainda soltando, outro programa): tenta de
        // novo por ~30 s em vez de desistir de vez — sem este servidor a sincronização de mods fica indisponível.
        let mut server = None;
        for attempt in 1..=15 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            match tiny_http::Server::http(addr.as_str()) {
                Ok(s) => {
                    eprintln!("[Registry] Servidor HTTP local iniciado em {}", addr);
                    server = Some(s);
                    break;
                }
                Err(e) => {
                    eprintln!("[Registry] Falha ao iniciar servidor HTTP local em {} (tentativa {}/15): {}", addr, attempt, e);
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
        let Some(server) = server else { return };
        // Teto de pedidos tratados ao mesmo tempo (um thread por pedido): quem insistir recebe 503.
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        while !stop.load(Ordering::SeqCst) {
            match server.recv_timeout(Duration::from_secs(1)) {
                Ok(Some(request)) => {
                    if radmin_peers_only {
                        let from_radmin = request.remote_addr().map_or(false, |a| radmin::is_radmin_ip(&a.ip().to_string()));
                        if !from_radmin {
                            respond_json(request, 403, "{\"error\":\"forbidden\"}");
                            continue;
                        }
                    }
                    if in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_REGISTRY_IN_FLIGHT {
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        respond_json(request, 503, "{\"error\":\"busy\"}");
                        continue;
                    }
                    let registry = registry.clone();
                    let active_short_code = active_short_code.clone();
                    let active_server_dir = active_server_dir.clone();
                    let in_flight = in_flight.clone();
                    thread::spawn(move || {
                        handle_registry_connection(request, &registry, &active_short_code, &active_server_dir);
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("[Registry] Erro no servidor HTTP local: {}", e);
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
        eprintln!("[Registry] Servidor HTTP em {} encerrado", addr);
    });
}

/// Acompanha o Radmin VPN a cada poucos segundos: atualiza o estado em cache (usado no heartbeat do host),
/// avisa a interface quando muda e mantém o servidor de mods escutando no IP do Radmin enquanto ele existir.
fn start_radmin_supervisor(
    app: tauri::AppHandle,
    registry: Arc<ServerRegistry>,
    active_short_code: Arc<Mutex<Option<String>>>,
    active_server_dir: Arc<Mutex<Option<String>>>,
) {
    thread::spawn(move || {
        let mut listener: Option<(String, Arc<AtomicBool>)> = None;
        loop {
            let st = radmin::status();
            if radmin::store_status(st.clone()) {
                let _ = app.emit("radmin-status", st.clone());
            }
            let same = matches!((&st.ip, &listener), (Some(ip), Some((cur, _))) if ip == cur);
            if !same {
                if let Some((_, stop)) = listener.take() {
                    stop.store(true, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(1200)); // dá tempo de o listener antigo largar a porta
                }
                if let Some(ip) = &st.ip {
                    let stop = Arc::new(AtomicBool::new(false));
                    start_registry_listener(format!("{}:25567", ip), registry.clone(), active_short_code.clone(), active_server_dir.clone(), stop.clone(), true);
                    listener = Some((ip.clone(), stop));
                }
            }
            thread::sleep(Duration::from_secs(8));
        }
    });
}

/// Responde com um corpo JSON e o status code dado — helper pra não repetir
/// a montagem de headers (Content-Type + CORS) em cada rota.
fn respond_json(request: tiny_http::Request, status: u16, body: &str) {
    let content_type = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    // Sem CORS de propósito: o servidor local só é consumido pelo sidecar (não por
    // navegador); "*" deixava qualquer site aberto no navegador do host consultá-lo.
    let response = tiny_http::Response::from_string(body.to_string())
        .with_status_code(tiny_http::StatusCode(status))
        .with_header(content_type);
    let _ = request.respond(response);
}

/// Decodifica percent-encoding ("%XX" e "+") de um valor de query string —
/// nomes de arquivo de mod frequentemente têm espaço/colchetes/etc (ex: "JEI
/// [1.20.1].jar"), e o lado Go escapa esses valores (url.QueryEscape) antes
/// de montar a URL de proxy (ver startHTTPServer no sidecar).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 3 <= bytes.len() => {
                // Sobre bytes (não fatiando o &str): "%" seguido de caractere multibyte
                // fazia s[i+1..i+3] cair no meio de um caractere e dar panic.
                let hex = |b: u8| (b as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Extrai o valor de um parâmetro de query string de uma URL completa
/// (ex: "/mods/file?code=ABC&name=Mod.jar").
fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        if kv.next()? == key {
            return Some(percent_decode(kv.next().unwrap_or("")));
        }
    }
    None
}

/// Um nome de arquivo de mod "seguro" pra servir: sem separador de pasta nem
/// ".." — é a única defesa entre a rota /mods/file e o resto do disco do
/// host (reforçada de novo por canonicalização em handle_mods_file).
fn is_safe_mod_filename(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..")
}

/// Despacha uma conexão já aceita pelo servidor HTTP do registro pra rota
/// certa. Só leitura, deliberadamente — ver o comentário do módulo acima.
fn handle_registry_connection(
    request: tiny_http::Request,
    registry: &ServerRegistry,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) {
    if *request.method() != tiny_http::Method::Get {
        respond_json(request, 405, "{\"error\":\"method not allowed\"}");
        return;
    }

    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("");

    match path {
        "/registry/resolve" | "/resolve" => {
            let code = query_param(&url, "code").unwrap_or_default();
            eprintln!("[Registry] Resolvendo código: '{}'", code);
            let found = registry.entries.lock().unwrap_or_else(|e| e.into_inner()).get(&code).cloned();
            match found {
                Some(entry) => {
                    let json = serde_json::to_string(&entry).unwrap_or_default();
                    respond_json(request, 200, &json);
                }
                None => {
                    eprintln!("[Registry] Código '{}' não encontrado no registro!", code);
                    respond_json(request, 404, &format!("{{\"error\":\"Servidor não encontrado para o código: {}\"}}", code));
                }
            }
        }
        "/registry/mods" | "/mods" => handle_mods_list(request, &url, active_short_code, active_server_dir),
        "/registry/mods/file" | "/mods/file" => handle_mods_file(request, &url, active_short_code, active_server_dir),
        "/registry/content" | "/content" => guest_content::handle_content_list(request, &url, active_short_code, active_server_dir),
        "/registry/content/file" | "/content/file" => guest_content::handle_content_file(request, &url, active_short_code, active_server_dir),
        "/status" => respond_json(request, 200, "{\"status\":\"ok\"}"),
        // Qualquer outro endpoint (inclui os antigos /list, /update, /remove —
        // removidos de propósito, não é falta de rota)
        _ => respond_json(request, 404, "{\"error\":\"Endpoint não encontrado\"}"),
    }
}

/// Confere se o `code` pedido pelo convidado é o mesmo short_code do
/// servidor que este host está hospedando agora, e retorna a pasta dele.
/// None quando não há servidor hospedado ou o código não confere — nos dois
/// casos a resposta certa pro chamador é 404 (não revela se o código existe
/// "em algum lugar", só se é o que ESTE host está servindo).
fn hosted_server_dir_for_code(
    code: &str,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let hosted_code = active_short_code.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    if hosted_code != code {
        return None;
    }
    active_server_dir.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// GET /mods?code={shortCode} — lista os mods da pasta mods/ do servidor
/// hospedado, cada um já com a origem resolvida (ver resolve_server_mods).
fn handle_mods_list(
    request: tiny_http::Request,
    url: &str,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) {
    let code = query_param(url, "code").unwrap_or_default();
    let dir = match hosted_server_dir_for_code(&code, active_short_code, active_server_dir) {
        Some(d) => d,
        None => {
            respond_json(request, 404, "{\"error\":\"server_not_hosted\"}");
            return;
        }
    };

    match resolve_server_mods(std::path::Path::new(&dir)) {
        Ok(mods) => {
            let json = serde_json::to_string(&mods).unwrap_or_else(|_| "[]".to_string());
            respond_json(request, 200, &json);
        }
        Err(e) => {
            eprintln!("[Registry] Falha ao resolver mods de {}: {}", dir, e);
            respond_json(request, 500, &format!("{{\"error\":\"{}\"}}", e.replace('"', "'")));
        }
    }
}

/// GET /mods/file?code={shortCode}&name={arquivo} — bytes de um mod
/// específico da pasta mods/ do servidor hospedado. Honra o header Range
/// (download retomável); sem Range, devolve o arquivo inteiro em streaming
/// (Response::from_file não carrega tudo em memória).
fn handle_mods_file(
    request: tiny_http::Request,
    url: &str,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) {
    use std::io::{Read, Seek, SeekFrom};

    let code = query_param(url, "code").unwrap_or_default();
    let dir = match hosted_server_dir_for_code(&code, active_short_code, active_server_dir) {
        Some(d) => d,
        None => {
            respond_json(request, 404, "{\"error\":\"server_not_hosted\"}");
            return;
        }
    };

    let name = query_param(url, "name").unwrap_or_default();
    if !is_safe_mod_filename(&name) {
        respond_json(request, 400, "{\"error\":\"invalid_filename\"}");
        return;
    }

    let mods_dir = std::path::Path::new(&dir).join("mods");
    let requested_path = mod_file_path(std::path::Path::new(&dir), &name);

    // Defesa em profundidade contra path traversal: além de rejeitar ".."
    // acima, confere que o caminho canonicalizado continua de fato dentro
    // da pasta mods/ (protege contra links simbólicos/junções escapando
    // dela, por exemplo).
    let canon_mods = match mods_dir.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            respond_json(request, 404, "{\"error\":\"mods_dir_not_found\"}");
            return;
        }
    };
    let canon_file = match requested_path.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            respond_json(request, 404, "{\"error\":\"mod_not_found\"}");
            return;
        }
    };
    if !canon_file.starts_with(&canon_mods) {
        respond_json(request, 400, "{\"error\":\"invalid_filename\"}");
        return;
    }

    serve_file_ranged(request, &canon_file);
}

/// Entrega um arquivo em streaming, honrando o header Range (download retomável). Quem chama já validou o caminho.
fn serve_file_ranged(request: tiny_http::Request, canon_file: &std::path::Path) {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = match File::open(canon_file) {
        Ok(f) => f,
        Err(_) => {
            respond_json(request, 404, "{\"error\":\"mod_not_found\"}");
            return;
        }
    };
    let total_len = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => {
            respond_json(request, 500, "{\"error\":\"stat_failed\"}");
            return;
        }
    };

    let range_header = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    if let Some(range_value) = range_header {
        if let Some((start, end)) = parse_byte_range(&range_value, total_len) {
            if file.seek(SeekFrom::Start(start)).is_ok() {
                let len = end - start + 1;
                let limited = file.take(len);
                let content_range = tiny_http::Header::from_bytes(
                    &b"Content-Range"[..],
                    format!("bytes {}-{}/{}", start, end, total_len).as_bytes(),
                )
                .unwrap();
                let accept_ranges = tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap();
                let response = tiny_http::Response::new(
                    tiny_http::StatusCode(206),
                    vec![content_range, accept_ranges],
                    limited,
                    Some(len as usize),
                    None,
                );
                let _ = request.respond(response);
                return;
            }
        }
        // Range inválido/não-satisfazível: cai pro arquivo inteiro abaixo
        // em vez de falhar — o cliente ainda consegue baixar, só sem retomar.
    }

    let accept_ranges = tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap();
    let response = tiny_http::Response::from_file(file).with_header(accept_ranges);
    let _ = request.respond(response);
}

/// Parseia um único intervalo "bytes=START-" ou "bytes=START-END" (a única
/// forma que o downloader do lado Rust gera — ver download_mod_file).
fn parse_byte_range(value: &str, total_len: u64) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    let mut parts = spec.splitn(2, '-');
    let start: u64 = parts.next()?.parse().ok()?;
    let end_str = parts.next().unwrap_or("");
    let end: u64 = if end_str.is_empty() {
        total_len.checked_sub(1)?
    } else {
        end_str.parse().ok()?
    };
    if start > end || end >= total_len {
        return None;
    }
    Some((start, end))
}

// ------------------------------------------------------------
// Resolução de origem dos mods (registro -> hash no Modrinth -> desconhecido)
// ------------------------------------------------------------

/// Entrada resolvida de um mod, exposta ao convidado via GET /mods.
#[derive(Serialize, Clone, Debug)]
struct ModManifestEntry {
    filename: String,
    size_bytes: u64,
    sha1: String,
    source: String, // "modrinth" | "unknown"
    url: Option<String>,
    /// Desativado no SERVIDOR por ser só de cliente, mas o convidado precisa dele (sombras, minimapa...). O arquivo
    /// do host é `<filename>.disabled`; `filename` já vem sem o sufixo, que é o nome que o convidado grava.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    client_only: bool,
}

/// Caminho do arquivo que a rota /mods/file serve para `name`. Um mod só de cliente fica no servidor como
/// `<nome>.jar.disabled`, mas o convidado o pede pelo nome do .jar.
fn mod_file_path(server_dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let mods_dir = server_dir.join("mods");
    let direct = mods_dir.join(name);
    if direct.exists() {
        return direct;
    }
    let disabled = mods_dir.join(format!("{}.disabled", name));
    if disabled.is_file() && (read_client_mods(server_dir).contains(name) || mod_identity::identify_jar(&disabled).client_only) {
        return disabled;
    }
    direct
}

/// Lista, por servidor, dos mods desativados porque só funcionam no cliente (o app grava ao desativar). Eles não
/// rodam no servidor, mas o convidado precisa recebê-los em "Preparar e jogar".
const CLIENT_MODS_FILE: &str = "cubicase-client-mods.json";

#[derive(Deserialize, Default)]
struct ClientModsFile {
    #[serde(default)]
    mods: Vec<String>,
}

fn read_client_mods(server_dir: &std::path::Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(server_dir.join(CLIENT_MODS_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<ClientModsFile>(&s).ok())
        .unwrap_or_default()
        .mods
        .into_iter()
        .filter(|n| is_safe_mod_filename(n) && n.to_lowercase().ends_with(".jar"))
        .collect()
}

/// Resolução cacheada de um arquivo, persistida em
/// "<server_dir>/cubeforge-mods-cache.json" — indexada por nome de arquivo,
/// válida enquanto tamanho+data de modificação não mudarem. Evita recalcular
/// hash e reconsultar o Modrinth a cada convidado que conecta.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct CachedModResolution {
    size_bytes: u64,
    mtime_secs: i64,
    sha1: String,
    source: String,
    url: Option<String>,
}

fn mods_cache_path(server_dir: &std::path::Path) -> std::path::PathBuf {
    server_dir.join("cubeforge-mods-cache.json")
}

fn read_mods_cache(server_dir: &std::path::Path) -> HashMap<String, CachedModResolution> {
    std::fs::read_to_string(mods_cache_path(server_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_mods_cache(server_dir: &std::path::Path, cache: &HashMap<String, CachedModResolution>) {
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let _ = std::fs::write(mods_cache_path(server_dir), json);
    }
}

/// Hash SHA1 de um arquivo em streaming (sem carregar tudo na memória —
/// mods podem passar de 100MB). Só roda quando o cache não bate (arquivo
/// novo ou modificado), não em todo pedido.
fn sha1_of_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let mut hasher = sha1_smol::Sha1::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.digest().to_string())
}

#[derive(Deserialize)]
struct ModrinthFileHashes {
    #[allow(dead_code)]
    sha1: Option<String>,
}

#[derive(Deserialize)]
struct ModrinthVersionFileLookup {
    url: String,
    primary: bool,
    #[allow(dead_code)]
    hashes: ModrinthFileHashes,
}

#[derive(Deserialize)]
struct ModrinthVersionLookup {
    #[allow(dead_code)]
    id: String,
    #[allow(dead_code)]
    project_id: String,
    files: Vec<ModrinthVersionFileLookup>,
}

/// Consulta em lote a API pública do Modrinth (sem API key) pra descobrir, a
/// partir do SHA1 de arquivos quaisquer — mesmo que nunca tenham passado
/// pelo instalador do próprio CubeForge — qual versão/projeto do Modrinth
/// cada um corresponde. É assim que ferramentas como o Modrinth App
/// reconhecem mods "soltos" numa pasta: um mod baixado manualmente de algum
/// lugar e jogado na pasta mods/ do servidor é identificado pelo conteúdo,
/// não por como chegou lá. Só funciona pra mods publicados no Modrinth; o
/// que não bate fica "unknown" pro chamador (resolve_server_mods), que cai
/// no fallback de baixar o arquivo direto deste host pela mesh.
async fn modrinth_lookup_by_sha1(hashes: &[String]) -> Result<HashMap<String, ModrinthVersionLookup>, String> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("FelipoArts/CubeForge/1.0 (+https://cubeforge.dev; contato: suporte@cubeforge.dev)")
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client
        .post("https://api.modrinth.com/v2/version_files")
        .json(&serde_json::json!({ "hashes": hashes, "algorithm": "sha1" }))
        .send()
        .await
        .map_err(|e| tr!("err.modrinthQuery", error = e))?;

    if !resp.status().is_success() {
        return Err(tr!("err.modrinthHttp", status = resp.status()));
    }

    resp.json::<HashMap<String, ModrinthVersionLookup>>()
        .await
        .map_err(|e| tr!("err.modrinthUnexpected", error = e))
}

/// Resolve a lista de mods atualmente na pasta mods/ de um servidor,
/// identificando a origem de cada um — ver comentário de
/// modrinth_lookup_by_sha1. Mods desabilitados (".jar.disabled") são
/// ignorados: o convidado só precisa do que o servidor vai carregar de
/// verdade. Bloqueante (hash de arquivo + 1 chamada de rede em lote) —
/// chamado de dentro de uma thread dedicada por requisição, nunca do loop
/// principal de accept.
fn resolve_server_mods(server_dir: &std::path::Path) -> Result<Vec<ModManifestEntry>, String> {
    let mods_dir = server_dir.join("mods");
    if !mods_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut cache = read_mods_cache(server_dir);
    let mut entries_out: Vec<ModManifestEntry> = Vec::new();
    // (filename, size, mtime, sha1) dos que precisam de consulta nova ao Modrinth.
    let mut pending: Vec<(String, String, bool, u64, i64, String)> = Vec::new();

    // Candidatos: os .jar ativos da pasta + os mods só de cliente que o app desativou (arquivo `.jar.disabled`,
    // listados em cubicase-client-mods.json). Tupla: (caminho, nome no disco/chave do cache, nome que o convidado grava, só de cliente).
    let mut candidates: Vec<(std::path::PathBuf, String, String, bool)> = Vec::new();
    for entry in std::fs::read_dir(&mods_dir).map_err(|e| e.to_string())?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let filename = match entry.file_name().to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        if !filename.to_lowercase().ends_with(".jar") {
            continue; // pula .jar.disabled e qualquer outra coisa na pasta
        }
        candidates.push((path, filename.clone(), filename, false));
    }
    let listed = read_client_mods(server_dir);
    for name in &listed {
        let on_disk = format!("{}.disabled", name);
        let path = mods_dir.join(&on_disk);
        // Se o mod voltou a ficar ativo, ele já entrou acima como mod normal.
        if path.is_file() {
            candidates.push((path, on_disk, name.clone(), true));
        }
    }
    // Servidores configurados ANTES desta lista existir: um `.jar.disabled` que o próprio jar (ou a lista de mods
    // conhecidos) identifica como só de cliente também vai para o convidado, sem depender de o host abrir a aba Mods.
    if let Ok(dir) = std::fs::read_dir(&mods_dir) {
        for entry in dir.flatten() {
            let path = entry.path();
            let Some(on_disk) = entry.file_name().to_str().map(str::to_string) else { continue };
            let Some(name) = on_disk.strip_suffix(".disabled").map(str::to_string) else { continue };
            if !path.is_file() || !name.to_lowercase().ends_with(".jar") || listed.contains(&name) || !is_safe_mod_filename(&name) {
                continue;
            }
            if mod_identity::identify_jar(&path).client_only {
                candidates.push((path, on_disk, name, true));
            }
        }
    }

    for (path, filename, out_name, client_only) in candidates {
        let metadata = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size_bytes = metadata.len();
        let mtime_secs = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if let Some(cached) = cache.get(&filename) {
            if cached.size_bytes == size_bytes && cached.mtime_secs == mtime_secs {
                entries_out.push(ModManifestEntry {
                    filename: out_name.clone(),
                    size_bytes,
                    sha1: cached.sha1.clone(),
                    source: cached.source.clone(),
                    url: cached.url.clone(),
                    client_only,
                });
                continue;
            }
        }

        match sha1_of_file(&path) {
            Ok(sha1) => pending.push((filename, out_name, client_only, size_bytes, mtime_secs, sha1)),
            Err(e) => eprintln!("[Registry] Falha ao calcular hash de {}: {}", filename, e),
        }
    }

    if !pending.is_empty() {
        let hashes: Vec<String> = pending.iter().map(|(_, _, _, _, _, h)| h.clone()).collect();
        let lookup = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(modrinth_lookup_by_sha1(&hashes)))
            .and_then(|r| r.ok())
            .unwrap_or_default();

        for (filename, out_name, client_only, size_bytes, mtime_secs, sha1) in pending {
            let (source, url) = match lookup.get(&sha1) {
                Some(v) => {
                    let file_url = v.files.iter().find(|f| f.primary).or_else(|| v.files.first()).map(|f| f.url.clone());
                    ("modrinth".to_string(), file_url)
                }
                None => ("unknown".to_string(), None),
            };

            cache.insert(
                filename.clone(),
                CachedModResolution { size_bytes, mtime_secs, sha1: sha1.clone(), source: source.clone(), url: url.clone() },
            );
            entries_out.push(ModManifestEntry { filename: out_name, size_bytes, sha1, source, url, client_only });
        }

        write_mods_cache(server_dir, &cache);
    }

    Ok(entries_out)
}

/// Comando Tauri: atualiza o registro de servidores.
/// Chamado pelo frontend quando um servidor é criado, iniciado ou parado.
#[tauri::command]
async fn update_server_registry(
    app: tauri::AppHandle,
    short_code: String,
    name: String,
    version: String,
    server_type: String,
    description: String,
    status: String,
    port: u16,
) -> Result<(), String> {
    let registry = app.state::<Arc<ServerRegistry>>();
    let entry = ServerRegistryEntry {
        short_code: short_code.clone(),
        name,
        version,
        server_type,
        description,
        status,
        port,
    };
    let mut entries = registry.entries.lock().unwrap_or_else(|e| e.into_inner());
    entries.insert(short_code, entry);
    Ok(())
}

/// Comando Tauri: remove um servidor do registro.
#[tauri::command]
async fn remove_server_registry(
    app: tauri::AppHandle,
    short_code: String,
) -> Result<(), String> {
    let registry = app.state::<Arc<ServerRegistry>>();
    let mut entries = registry.entries.lock().unwrap_or_else(|e| e.into_inner());
    entries.remove(&short_code);
    Ok(())
}

/// Comando Tauri: descobre informações de um servidor pelo código de convite completo.
/// O guest chama este comando APÓS conectar na mesh para obter metadados.
/// Faz uma requisição HTTP para o host pelo túnel P2P (porta 25566).
/// O sidecar Go extrai o shortCode e consulta o registro do Rust.
///
/// Inclui retry automático com backoff para dar tempo do servidor HTTP iniciar.
#[tauri::command]
async fn discover_server(
    app: tauri::AppHandle,
    host_ip: String,
    short_code: String,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, &format!("[discover_server] Iniciando descoberta: host_ip={}, short_code={}", host_ip, short_code));
    
    let url = format!("http://{}:25566/resolve?code={}", host_ip, short_code);
    log_to_file(&app, &format!("[discover_server] URL da requisição: {}", url));
    
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| {
            let msg = format!("[discover_server] Erro ao criar cliente HTTP: {}", e);
            log_to_file(&app, &msg);
            e.to_string()
        })?;
    
    // Tentar com retry: até 5 tentativas com 1 segundo de intervalo
    let max_attempts = 5;
    let mut last_error = String::new();
    
    for attempt in 1..=max_attempts {
        log_to_file(&app, &format!("[discover_server] Tentativa {}/{} - Enviando requisição GET...", attempt, max_attempts));
        
        match client.get(&url).send().await {
            Ok(response) => {
                log_to_file(&app, &format!("[discover_server] Resposta recebida: HTTP {}", response.status()));
                
                let status_code = response.status();
                if !status_code.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    let msg = format!("[discover_server] Host retornou erro: HTTP {}. Body: {}", status_code, body);
                    log_to_file(&app, &msg);
                    return Err(msg);
                }
                
                let data: serde_json::Value = response.json().await.map_err(|e| {
                    let msg = format!("[discover_server] Falha ao parsear resposta do host: {}", e);
                    log_to_file(&app, &msg);
                    msg
                })?;
                
                log_to_file(&app, &format!("[discover_server] Servidor encontrado: {:?}", data));
                return Ok(data);
            }
            Err(e) => {
                last_error = format!("[discover_server] Falha ao conectar ao host {}:25566 (tentativa {}/{}): {}", host_ip, attempt, max_attempts, e);
                log_to_file(&app, &last_error);
                
                if attempt < max_attempts {
                    log_to_file(&app, &format!("[discover_server] Aguardando 1s antes da próxima tentativa..."));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
    
    Err(last_error)
}

// ============================================================
// Camada de Sincronização com API Central (SyncEngine)
// ============================================================
//
// Esta camada substitui os comandos diretos de API por um sistema
// robusto de fila persistente com retry, backoff exponencial e
// telemetria operacional.
//
// Conceitos:
// - SyncQueue: Fila persistente em disco de operações pendentes
// - SyncEngine: Motor que processa a fila periodicamente
// - SyncTelemetry: Métricas de diagnóstico operacional
//
// Fluxo:
// 1. Comando Tauri → enfileira operação + tenta executar imediatamente
// 2. Se falhar (sem internet, API indisponível), fica na fila
// 3. SyncEngine processa a fila a cada 30s com backoff exponencial
// 4. Quando a conexão voltar, as operações são sincronizadas automaticamente

use uuid::Uuid;

/// URL base da API Central do CubeForge
const API_BASE_URL: &str = "https://cubeforge-api.cubeforge.workers.dev";

// ============================================================
// Tipos da Fila de Sincronização
// ============================================================

/// Tipos de operação suportados pela fila de sincronização
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
enum SyncOperationType {
    RegisterServer,
    UpdateServer,
    DeleteServer,
    CreateSession,
    UpdateSession,
    DeleteSession,
    Heartbeat,
}

/// Uma operação na fila de sincronização
#[derive(Serialize, Deserialize, Clone, Debug)]
struct SyncOperation {
    id: String,                    // UUID único da operação
    op_type: SyncOperationType,    // Tipo da operação
    payload: serde_json::Value,    // Payload da operação
    created_at: String,            // Timestamp ISO de criação
    retry_count: u32,              // Número de tentativas já realizadas
    last_attempt: Option<String>,  // Timestamp ISO da última tentativa
}

/// Estado da fila de sincronização
#[derive(Serialize, Deserialize, Clone, Debug)]
struct SyncQueueState {
    operations: Vec<SyncOperation>,
}

/// Métricas de telemetria operacional
#[derive(Serialize, Deserialize, Clone, Debug)]
struct SyncTelemetry {
    total_sync_attempts: u64,
    total_sync_success: u64,
    total_sync_failures: u64,
    total_retries: u64,
    pending_operations: usize,
    failed_operations: usize,
    avg_response_time_ms: f64,
    last_sync_time: Option<String>,
    api_available: bool,
}

impl Default for SyncTelemetry {
    fn default() -> Self {
        Self {
            total_sync_attempts: 0,
            total_sync_success: 0,
            total_sync_failures: 0,
            total_retries: 0,
            pending_operations: 0,
            failed_operations: 0,
            avg_response_time_ms: 0.0,
            last_sync_time: None,
            api_available: false,
        }
    }
}

// ============================================================
// Gerenciamento da Fila Persistente
// ============================================================
//
// TODA leitura+mutação+escrita do arquivo da fila (enqueue/remove/mark-failed/
// cleanup) passa por SYNC_QUEUE_LOCK como uma seção crítica só-síncrona (nunca
// segurada através de um `.await`, já que load/save são só std::fs). Sem isso
// havia uma corrida clássica de "última escrita vence": process_sync_queue
// carregava a fila UMA VEZ, processava várias operações (cada `.await` de rede
// podia levar segundos), e só regravava o arquivo INTEIRO no final — uma
// sync_register_server/sync_update_server chamada pelo usuário nesse meio
// tempo enfileirava e salvava a própria operação normalmente, mas o save final
// do process_sync_queue (calculado a partir do estado de ANTES) sobrescrevia
// o arquivo por cima, apagando silenciosamente a operação que acabara de ser
// enfileirada. Agora cada operação individual é removida/atualizada assim que
// seu próprio resultado é conhecido (ver process_sync_queue), nunca em lote.
static SYNC_QUEUE_LOCK: Mutex<()> = Mutex::new(());

/// Obtém o caminho do arquivo de fila de sincronização
fn get_sync_queue_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let data_dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    Ok(data_dir.join("cubeforge_sync_queue.json"))
}

/// Carrega a fila de sincronização do disco. Chame só dentro de uma seção
/// crítica de SYNC_QUEUE_LOCK se o resultado for usado para decidir uma
/// escrita — leituras "de relance" (ex: telemetria) não precisam do lock.
fn load_sync_queue(app: &tauri::AppHandle) -> SyncQueueState {
    let path = match get_sync_queue_path(app) {
        Ok(p) => p,
        Err(_) => return SyncQueueState { operations: Vec::new() },
    };

    if path.exists() {
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                serde_json::from_str(&content).unwrap_or(SyncQueueState { operations: Vec::new() })
            }
            Err(_) => SyncQueueState { operations: Vec::new() },
        }
    } else {
        SyncQueueState { operations: Vec::new() }
    }
}

/// Salva a fila de sincronização no disco
fn save_sync_queue(app: &tauri::AppHandle, state: &SyncQueueState) {
    let path = match get_sync_queue_path(app) {
        Ok(p) => p,
        Err(_) => return,
    };

    if let Ok(content) = serde_json::to_string(state) {
        let _ = atomic_write(&path, content.as_bytes());
    }
}

/// Adiciona uma operação à fila de sincronização (atômico — ver SYNC_QUEUE_LOCK).
fn enqueue_operation(
    app: &tauri::AppHandle,
    op_type: SyncOperationType,
    payload: serde_json::Value,
) -> String {
    let _guard = SYNC_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = load_sync_queue(app);
    let id = Uuid::new_v4().to_string();

    let operation = SyncOperation {
        id: id.clone(),
        op_type,
        payload,
        created_at: chrono::Utc::now().to_rfc3339(),
        retry_count: 0,
        last_attempt: None,
    };

    // Limitar a 100 operações na fila (descarta as mais antigas)
    if queue.operations.len() >= 100 {
        queue.operations.remove(0);
    }

    queue.operations.push(operation);
    save_sync_queue(app, &queue);

    id
}

/// Remove uma operação da fila pelo ID (atômico — ver SYNC_QUEUE_LOCK).
fn remove_operation(app: &tauri::AppHandle, operation_id: &str) {
    let _guard = SYNC_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = load_sync_queue(app);
    queue.operations.retain(|op| op.id != operation_id);
    save_sync_queue(app, &queue);
}

/// Registra que uma tentativa de `operation_id` falhou — incrementa
/// retry_count e atualiza last_attempt SÓ dessa operação (atômico — ver
/// SYNC_QUEUE_LOCK). Se a operação já não estiver mais na fila (removida por
/// outra chamada concorrente nesse meio tempo, ex: o usuário apagou o
/// servidor), não faz nada — não a recria.
fn mark_operation_failed(app: &tauri::AppHandle, operation_id: &str) {
    let _guard = SYNC_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = load_sync_queue(app);
    if let Some(op) = queue.operations.iter_mut().find(|o| o.id == operation_id) {
        op.retry_count += 1;
        op.last_attempt = Some(chrono::Utc::now().to_rfc3339());
    }
    save_sync_queue(app, &queue);
}

/// Remove operações expiradas (> 24h) da fila (atômico — ver SYNC_QUEUE_LOCK).
fn cleanup_expired_operations(app: &tauri::AppHandle) {
    let _guard = SYNC_QUEUE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut queue = load_sync_queue(app);
    let cutoff = chrono::Utc::now() - chrono::Duration::hours(24);

    queue.operations.retain(|op| {
        if let Ok(created) = chrono::DateTime::parse_from_rfc3339(&op.created_at) {
            created > cutoff
        } else {
            true
        }
    });

    save_sync_queue(app, &queue);
}

// ============================================================
// Execução de Operações Individuais
// ============================================================

/// Executa uma operação de sincronização contra a API Central.
/// Retorna Ok(()) se bem-sucedido, Err(String) se falhou.
async fn execute_sync_operation(
    app: &tauri::AppHandle,
    op: &SyncOperation,
    telemetry: &Arc<Mutex<SyncTelemetry>>,
) -> Result<(), String> {
    let start = Instant::now();
    
    let result = match op.op_type {
        SyncOperationType::RegisterServer => {
            execute_register_server(app, &op.payload).await
        }
        SyncOperationType::UpdateServer => {
            execute_update_server(app, &op.payload).await
        }
        SyncOperationType::DeleteServer => {
            execute_delete_server(app, &op.payload).await
        }
        SyncOperationType::CreateSession => {
            execute_create_session(app, &op.payload).await
        }
        SyncOperationType::UpdateSession => {
            execute_update_session(app, &op.payload).await
        }
        SyncOperationType::DeleteSession => {
            execute_delete_session(app, &op.payload).await
        }
        SyncOperationType::Heartbeat => {
            execute_heartbeat(app, &op.payload).await
        }
    };
    
    let elapsed = start.elapsed().as_millis() as f64;
    
    // Atualizar telemetria
    {
        let mut t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.total_sync_attempts += 1;
        t.last_sync_time = Some(chrono::Utc::now().to_rfc3339());
        
        // Média móvel do tempo de resposta
        if t.avg_response_time_ms == 0.0 {
            t.avg_response_time_ms = elapsed;
        } else {
            t.avg_response_time_ms = (t.avg_response_time_ms * 0.9) + (elapsed * 0.1);
        }
        
        match &result {
            Ok(_) => {
                t.total_sync_success += 1;
                t.api_available = true;
            }
            Err(_) => {
                t.total_sync_failures += 1;
                t.api_available = false;
            }
        }
    }
    
    result
}

/// Anexa o segredo de dono do servidor (ver owner_secret.rs) a uma chamada de
/// dono à API Central.
fn with_owner(req: reqwest::RequestBuilder, short_code: &str) -> reqwest::RequestBuilder {
    req.header("X-Owner-Secret", owner_secret::get_or_create(short_code))
}

/// Garante que este app ainda consegue provar que é o dono do código do
/// servidor na API Central. Se a API responder 403 (o segredo se perdeu, ou
/// outra pessoa reivindicou o código antes), o servidor NÃO fica preso: o app
/// registra o mesmo servidor com um código novo (e segredo novo), grava no
/// `cubicase-meta.json` e devolve o código novo — a hospedagem segue normal,
/// só muda o código de convite. Qualquer outro resultado (rede fora, 5xx,
/// sucesso) devolve None: nada a fazer agora, a fila de sync cuida do resto.
pub(crate) async fn ensure_server_ownership(app: &tauri::AppHandle, cfg: &hosting::HostingConfig) -> Option<String> {
    let url = format!("{}/api/v1/servers", API_BASE_URL);
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().ok()?;
    let mut payload = serde_json::json!({
        "name": cfg.name,
        "version": cfg.version,
        "serverType": cfg.server_type,
        "description": cfg.description,
        "forgeVersion": cfg.forge_version,
        "modLoaderVersion": cfg.mod_loader_version,
        "shortCode": cfg.short_code,
    });
    let probe = with_owner(client.post(&url).json(&payload), &cfg.short_code).send().await.ok()?;
    if probe.status().as_u16() != 403 {
        return None;
    }

    log_to_file(app, &format!("[SYNC] Dono do código {} não confirmado (403): registrando o servidor com um código novo.", cfg.short_code));
    payload.as_object_mut()?.remove("shortCode");
    let resp = client.post(&url).json(&payload).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let data = body.get("data")?;
    let new_code = data.get("shortCode")?.as_str()?.to_string();
    let secret = data.get("ownerSecret")?.as_str()?.to_string();
    owner_secret::adopt_rotated(&cfg.short_code, &new_code, &secret, &cfg.server_dir);
    log_to_file(app, &format!("[SYNC] Código novo emitido: {} -> {}", cfg.short_code, new_code));
    let _ = app.emit("server-code-rotated", serde_json::json!({
        "serverDir": cfg.server_dir,
        "oldCode": cfg.short_code,
        "newCode": new_code,
    }));
    Some(new_code)
}

/// POST /api/v1/servers — Criar servidor
async fn execute_register_server(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let url = format!("{}/api/v1/servers", API_BASE_URL);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    // Com shortCode (o normal): usa/cria o segredo desse código. Sem código, a API
    // gera o código E o segredo, que volta uma única vez na resposta e é guardado.
    let known_code = payload.get("shortCode").and_then(|v| v.as_str()).filter(|c| !c.is_empty());
    let mut req = client.post(&url).json(payload);
    if let Some(code) = known_code {
        req = with_owner(req, code);
    }
    let response = req
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;

    let status = response.status();
    let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;

    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status, body));
    }

    if known_code.is_none() {
        let data = body.get("data");
        if let (Some(code), Some(secret)) = (
            data.and_then(|d| d.get("shortCode")).and_then(|v| v.as_str()),
            data.and_then(|d| d.get("ownerSecret")).and_then(|v| v.as_str()),
        ) {
            owner_secret::set(code, secret);
        }
    }

    log_to_file(app, &format!("[SYNC] Servidor registrado: {:?}", body.get("data").and_then(|d| d.get("shortCode"))));
    Ok(())
}

/// PATCH /api/v1/servers/:shortCode — Atualizar servidor
async fn execute_update_server(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = with_owner(client.patch(&url), short_code)
        .json(payload)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    
    log_to_file(app, &format!("[SYNC] Servidor atualizado: {}", short_code));
    Ok(())
}

/// DELETE /api/v1/servers/:shortCode — Remover servidor
async fn execute_delete_server(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = with_owner(client.delete(&url), short_code)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    owner_secret::remove(short_code);
    
    log_to_file(app, &format!("[SYNC] Servidor removido: {}", short_code));
    Ok(())
}

/// POST /api/v1/servers/:shortCode/sessions — Criar/atualizar sessão
async fn execute_create_session(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}/sessions", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = client.post(&url)
        .json(payload)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    
    log_to_file(app, &format!("[SYNC] Sessão criada: {}", short_code));
    Ok(())
}

/// POST /api/v1/servers/:shortCode/heartbeat — Atualizar sessão (via heartbeat com status)
/// A API Central não tem PATCH /sessions. O heartbeat aceita status e currentPlayers no body.
async fn execute_update_session(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}/heartbeat", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = with_owner(client.post(&url), short_code)
        .json(payload)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    
    log_to_file(app, &format!("[SYNC] Sessão atualizada via heartbeat: {}", short_code));
    Ok(())
}

/// DELETE /api/v1/servers/:shortCode/sessions — Encerrar sessão
async fn execute_delete_session(app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}/sessions", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = client.delete(&url)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    
    log_to_file(app, &format!("[SYNC] Sessão encerrada: {}", short_code));
    Ok(())
}

/// POST /api/v1/servers/:shortCode/heartbeat — Heartbeat
async fn execute_heartbeat(_app: &tauri::AppHandle, payload: &serde_json::Value) -> Result<(), String> {
    let short_code = payload.get("shortCode").and_then(|v| v.as_str()).ok_or_else(|| tr!("err.shortCodeRequired"))?;
    let url = format!("{}/api/v1/servers/{}/heartbeat", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    
    let response = with_owner(client.post(&url), short_code)
        .json(payload)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;
    
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("HTTP {}: {}", status, body));
    }
    
    Ok(())
}

// ============================================================
// Motor de Sincronização (SyncEngine)
// ============================================================

/// Processa a fila de sincronização, executando operações pendentes.
/// Usa backoff exponencial para retry: 30s, 1min, 2min, 4min, 8min, 16min (max)
async fn process_sync_queue(
    app: tauri::AppHandle,
    telemetry: Arc<Mutex<SyncTelemetry>>,
) {
    let queue = load_sync_queue(&app);
    if queue.operations.is_empty() {
        return;
    }
    
    log_to_file(&app, &format!("[SYNC] Processando {} operações pendentes...", queue.operations.len()));

    // Cada operação é removida/atualizada individualmente assim que seu próprio
    // resultado é conhecido (remove_operation/mark_operation_failed, ambas
    // atômicas via SYNC_QUEUE_LOCK) em vez de acumular num Vec `remaining` e
    // regravar o arquivo inteiro só no final — isso é o que causava a corrida
    // de "perde a última escrita" com enqueue_operation chamado por outra
    // task (ex: usuário renomeando/apagando o servidor) enquanto esta função
    // ainda está no meio de várias chamadas de rede (`.await`, podem levar
    // segundos cada). `queue` aqui é só um retrato do início do tick — usado
    // pra decidir O QUE tentar agora, nunca reescrito de volta em lote.
    for op in queue.operations {
        // Calcular backoff: 30s * 2^retry_count, max 16 min
        let backoff_seconds = std::cmp::min(30 * (2u64.pow(op.retry_count)), 960); // 16 min
        let should_retry = match &op.last_attempt {
            Some(last) => {
                if let Ok(last_time) = chrono::DateTime::parse_from_rfc3339(last) {
                    let elapsed = chrono::Utc::now().signed_duration_since(last_time);
                    elapsed.num_seconds() >= backoff_seconds as i64
                } else {
                    true
                }
            }
            None => true, // Nunca tentou, pode tentar agora
        };

        if !should_retry {
            continue;
        }

        // Máximo de 5 tentativas
        if op.retry_count >= 5 {
            log_to_file(&app, &format!("[SYNC] Operação {} excedeu 5 tentativas. Removendo da fila.", op.id));
            {
                let mut t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
                t.failed_operations += 1;
            }
            remove_operation(&app, &op.id);
            continue;
        }

        // Tentar executar
        match execute_sync_operation(&app, &op, &telemetry).await {
            Ok(_) => {
                log_to_file(&app, &format!("[SYNC] Operação {} executada com sucesso.", op.id));
                remove_operation(&app, &op.id);
            }
            Err(e) => {
                log_to_file(&app, &format!("[SYNC] Operação {} falhou (tentativa {}/5): {}", op.id, op.retry_count + 1, e));
                {
                    let mut t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    t.total_retries += 1;
                }
                mark_operation_failed(&app, &op.id);
            }
        }
    }

    // Telemetria de pendentes: lê o estado ATUAL do arquivo (não o retrato do
    // início do tick), já refletindo tudo que foi removido/atualizado acima
    // mais qualquer enqueue concorrente que tenha acontecido nesse meio tempo.
    {
        let current = load_sync_queue(&app);
        let mut t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
        t.pending_operations = current.operations.len();
    }

    // Limpar operações expiradas
    cleanup_expired_operations(&app);
}

// ============================================================
// Comandos Tauri da Camada de Sincronização
// ============================================================

/// Registra um servidor na API Central (via fila de sincronização).
/// Enfileira a operação e tenta executar imediatamente.
#[tauri::command]
async fn sync_register_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
    name: String,
    version: String,
    server_type: String,
    description: String,
    short_code: Option<String>,
    owner: Option<String>,
    forge_version: Option<String>,
    mod_loader_version: Option<String>,
    server_dir: Option<String>,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, &format!("[SYNC] sync_register_server: name={}, version={}", name, version));

    // Guarda o shortCode ativo para que o shutdown gracioso saiba qual servidor
    // notificar como offline caso o app seja fechado sem um heartbeat prévio.
    // Junto com `server_dir`, é também o que a rota mesh "GET /mods" usa pra
    // saber qual servidor (e qual pasta) ESTE host está servindo agora — ver
    // AppState::active_server_dir e handle_mods_list.
    if let Some(ref sc) = short_code {
        *state.active_short_code.lock().unwrap_or_else(|e| e.into_inner()) = Some(sc.clone());
    }
    if let Some(ref dir) = server_dir {
        *state.active_server_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    }
    // Segredo de dono: a pasta do servidor e a fonte (acompanha o servidor entre PCs).
    if let (Some(sc), Some(dir)) = (short_code.as_deref(), server_dir.as_deref()) {
        owner_secret::sync_with_meta(sc, dir);
    }

    let payload = serde_json::json!({
        "name": name,
        "version": version,
        "serverType": server_type,
        "description": description,
        "shortCode": short_code,
        "owner": owner,
        "forgeVersion": forge_version,
        "modLoaderVersion": mod_loader_version,
    });
    
    let op_id = enqueue_operation(&app, SyncOperationType::RegisterServer, payload.clone());
    log_to_file(&app, &format!("[SYNC] Operação enfileirada: {}", op_id));
    
    // Tentar executar imediatamente
    let op = SyncOperation {
        id: op_id.clone(),
        op_type: SyncOperationType::RegisterServer,
        payload: payload.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        retry_count: 0,
        last_attempt: None,
    };
    
    match execute_sync_operation(&app, &op, &telemetry).await {
        Ok(_) => {
            remove_operation(&app, &op_id);
            log_to_file(&app, "[SYNC] Servidor registrado com sucesso!");
            Ok(serde_json::json!({
                "success": true,
                "code": "SERVER_CREATED",
                "message": "Servidor registrado com sucesso.",
                "data": payload,
            }))
        }
        Err(e) => {
            log_to_file(&app, &format!("[SYNC] Falha ao registrar (ficou na fila): {}", e));
            Ok(serde_json::json!({
                "success": true,
                "code": "QUEUED",
                "message": tr!("err.queuedForSync"),
                "data": {
                    "operationId": op_id,
                    "pending": true,
                },
            }))
        }
    }
}

/// Registra o servidor na API Central AGORA e só isso: sem fila, sem mexer em qual servidor este PC está hospedando.
/// É o que as Configurações usam para liberar link de convite, endereço, ícone, aparência e Discord antes de o
/// servidor ter sido ligado pela primeira vez. Falha (sem internet, recusado) devolve o motivo como erro, em vez de
/// ficar na fila: quem chama precisa saber na hora se deu certo.
#[tauri::command]
async fn register_server_now(
    app: tauri::AppHandle,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
    name: String,
    version: String,
    server_type: String,
    description: String,
    short_code: String,
    forge_version: Option<String>,
    mod_loader_version: Option<String>,
    server_dir: String,
) -> Result<(), String> {
    log_to_file(&app, &format!("[SYNC] register_server_now: name={}", name));
    owner_secret::sync_with_meta(&short_code, &server_dir);
    let payload = serde_json::json!({
        "name": name,
        "version": version,
        "serverType": server_type,
        "description": description,
        "shortCode": short_code,
        "owner": serde_json::Value::Null,
        "forgeVersion": forge_version,
        "modLoaderVersion": mod_loader_version,
    });
    let op = SyncOperation {
        id: format!("register-now-{}", short_code),
        op_type: SyncOperationType::RegisterServer,
        payload,
        created_at: chrono::Utc::now().to_rfc3339(),
        retry_count: 0,
        last_attempt: None,
    };
    execute_sync_operation(&app, &op, &telemetry).await
}

/// Atualiza metadados do servidor na API Central.
#[tauri::command]
async fn sync_update_server(
    app: tauri::AppHandle,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
    short_code: String,
    name: Option<String>,
    version: Option<String>,
    description: Option<String>,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, &format!("[SYNC] sync_update_server: short_code={}", short_code));
    
    let mut payload = serde_json::json!({
        "shortCode": short_code,
    });
    
    if let Some(n) = name { payload["name"] = serde_json::json!(n); }
    if let Some(v) = version { payload["version"] = serde_json::json!(v); }
    if let Some(d) = description { payload["description"] = serde_json::json!(d); }
    
    let op_id = enqueue_operation(&app, SyncOperationType::UpdateServer, payload);
    
    // Tentar executar imediatamente
    let queue = load_sync_queue(&app);
    if let Some(op) = queue.operations.iter().find(|o| o.id == op_id) {
        match execute_sync_operation(&app, op, &telemetry).await {
            Ok(_) => {
                remove_operation(&app, &op_id);
                Ok(serde_json::json!({ "success": true, "code": "SERVER_UPDATED", "message": "Servidor atualizado." }))
            }
            Err(e) => {
                Ok(serde_json::json!({
                    "success": true, "code": "QUEUED",
                    "message": tr!("err.queuedWithError", error = e),
                    "data": { "operationId": op_id, "pending": true },
                }))
            }
        }
    } else {
        Ok(serde_json::json!({ "success": true, "code": "QUEUED", "message": tr!("err.queued") }))
    }
}

/// Remove um servidor da API Central.
#[tauri::command]
async fn sync_delete_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
    short_code: String,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, &format!("[SYNC] sync_delete_server: short_code={}", short_code));

    {
        let mut active = state.active_short_code.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_deref() == Some(short_code.as_str()) {
            *active = None;
            *state.active_server_dir.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    let payload = serde_json::json!({ "shortCode": short_code });
    let op_id = enqueue_operation(&app, SyncOperationType::DeleteServer, payload);
    
    // Tentar executar imediatamente
    let queue = load_sync_queue(&app);
    if let Some(op) = queue.operations.iter().find(|o| o.id == op_id) {
        match execute_sync_operation(&app, op, &telemetry).await {
            Ok(_) => {
                remove_operation(&app, &op_id);
                Ok(serde_json::json!({ "success": true, "code": "SERVER_DELETED", "message": "Servidor removido." }))
            }
            Err(e) => {
                Ok(serde_json::json!({
                    "success": true, "code": "QUEUED",
                    "message": tr!("err.queuedWithError", error = e),
                    "data": { "operationId": op_id, "pending": true },
                }))
            }
        }
    } else {
        Ok(serde_json::json!({ "success": true, "code": "QUEUED", "message": tr!("err.queued") }))
    }
}

/// Estado do Radmin VPN neste computador (instalado / serviço rodando / IP). Roda fora da thread da UI:
/// consulta processos do Windows. Alimenta o plano B de conexão (ver radmin.rs).
#[tauri::command]
async fn get_radmin_status() -> radmin::RadminStatus {
    tauri::async_runtime::spawn_blocking(radmin::status).await.unwrap_or_default()
}

/// O `winget` (instalador oficial do Windows) existe aqui? Decide se a interface oferece "Instalar".
#[tauri::command]
async fn radmin_winget_available() -> bool {
    tauri::async_runtime::spawn_blocking(radmin::winget_available).await.unwrap_or(false)
}

/// Instala o Radmin VPN pelo winget. Erros: "WINGET_MISSING" | "INSTALL_FAILED".
#[tauri::command]
async fn install_radmin() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(radmin::install_with_winget).await.map_err(|e| e.to_string())?
}

/// O host (IP do Radmin) responde nesta porta? Só aceita endereços da faixa do Radmin.
#[tauri::command]
async fn radmin_probe(host: String, port: u16) -> bool {
    tauri::async_runtime::spawn_blocking(move || radmin::probe(&host, port, Duration::from_millis(2500))).await.unwrap_or(false)
}

/// URL da lista de mods do host na rede do Radmin. Só aceita IP do Radmin e código alfanumérico: o
/// endereço, a porta (25567) e o caminho são fixos, então o comando não serve para consultar mais nada.
fn radmin_mods_url(host: &str, code: &str) -> Result<reqwest::Url, String> {
    radmin_url(host, code, "mods")
}

/// Igual a `radmin_mods_url`, para um dos dois caminhos fixos: "mods" ou "content".
fn radmin_url(host: &str, code: &str, path: &str) -> Result<reqwest::Url, String> {
    if !radmin::is_radmin_ip(host) {
        return Err("INVALID_HOST".into());
    }
    if code.is_empty() || code.len() > 16 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("INVALID_CODE".into());
    }
    if path != "mods" && path != "content" {
        return Err("INVALID_HOST".into());
    }
    reqwest::Url::parse_with_params(&format!("http://{}:25567/{}", host, path), &[("code", code)]).map_err(|_| "INVALID_HOST".to_string())
}

/// Lista de mods do servidor hospedado, buscada no host pela rede do Radmin (plano B). É feita aqui, e não
/// pela interface, porque a permissão de rede do webview não consegue expressar "qualquer IP do Radmin"
/// (o Tauri lê "26." como início de um IPv4 e o converte), e liberar a porta para qualquer endereço seria largo demais.
/// Erros: "INVALID_HOST" | "INVALID_CODE" | "UNREACHABLE" | "NOT_HOSTING" | "HTTP_<n>" | "TOO_LARGE".
#[tauri::command]
async fn fetch_radmin_mods_list(host: String, code: String) -> Result<String, String> {
    let url = radmin_mods_url(&host, &code)?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|_| "UNREACHABLE".to_string())?;
    let resp = client.get(url).send().await.map_err(|_| "UNREACHABLE".to_string())?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err("NOT_HOSTING".into());
    }
    if !status.is_success() {
        return Err(format!("HTTP_{}", status.as_u16()));
    }
    if resp.content_length().map_or(false, |n| n > 5_000_000) {
        return Err("TOO_LARGE".into());
    }
    resp.text().await.map_err(|_| "UNREACHABLE".to_string())
}

/// Texturas e shaders que o host oferece, buscados pela rede do Radmin (plano B). Mesmos erros de `fetch_radmin_mods_list`.
#[tauri::command]
async fn fetch_radmin_content_list(host: String, code: String) -> Result<String, String> {
    let url = radmin_url(&host, &code, "content")?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|_| "UNREACHABLE".to_string())?;
    let resp = client.get(url).send().await.map_err(|_| "UNREACHABLE".to_string())?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err("NOT_HOSTING".into());
    }
    if !status.is_success() {
        return Err(format!("HTTP_{}", status.as_u16()));
    }
    if resp.content_length().map_or(false, |n| n > 5_000_000) {
        return Err("TOO_LARGE".into());
    }
    resp.text().await.map_err(|_| "UNREACHABLE".to_string())
}

/// Lista de mods ("mods") ou de texturas e shaders ("content") do host pelo P2P, buscada na porta local do programa de
/// conexão (127.0.0.1:25568). Também é feita aqui, e não pela interface: a permissão de rede do webview não libera o
/// endereço local, e o endereço, a porta e os caminhos são fixos, então o comando não consulta mais nada.
/// Mesmos erros de `fetch_radmin_mods_list`.
#[tauri::command]
async fn fetch_p2p_list(code: String, path: String) -> Result<String, String> {
    if code.is_empty() || code.len() > 16 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("INVALID_CODE".into());
    }
    if path != "mods" && path != "content" {
        return Err("INVALID_HOST".into());
    }
    let url = reqwest::Url::parse_with_params(&format!("http://127.0.0.1:25568/{}", path), &[("code", code.as_str())]).map_err(|_| "INVALID_HOST".to_string())?;
    // Logo depois de conectar o canal com o host pode levar alguns segundos para abrir: tenta de novo antes de desistir.
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build().map_err(|_| "UNREACHABLE".to_string())?;
    let mut resp = None;
    for attempt in 0..4 {
        match client.get(url.clone()).send().await {
            Ok(r) => {
                resp = Some(r);
                break;
            }
            Err(_) if attempt < 3 => tokio::time::sleep(Duration::from_millis(1500)).await,
            Err(_) => {}
        }
    }
    let resp = resp.ok_or_else(|| "UNREACHABLE".to_string())?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Err("NOT_HOSTING".into());
    }
    if !status.is_success() {
        return Err(format!("HTTP_{}", status.as_u16()));
    }
    if resp.content_length().map_or(false, |n| n > 5_000_000) {
        return Err("TOO_LARGE".into());
    }
    resp.text().await.map_err(|_| "UNREACHABLE".to_string())
}

/// O firewall já deixa o Minecraft/app receberem conexões da rede do Radmin? (false = falta criar regra)
#[tauri::command]
async fn radmin_firewall_ok(app: tauri::AppHandle) -> bool {
    let Ok(dir) = app.path().app_local_data_dir() else { return false };
    tauri::async_runtime::spawn_blocking(move || radmin::missing_firewall_rules(&dir).is_empty()).await.unwrap_or(false)
}

/// Cria as regras de firewall do Radmin, com a confirmação de administrador do Windows.
/// Erros: "CANCELLED" | "FAILED".
#[tauri::command]
async fn allow_radmin_firewall(app: tauri::AppHandle) -> Result<(), String> {
    let dir = app.path().app_local_data_dir().map_err(|_| "FAILED".to_string())?;
    tauri::async_runtime::spawn_blocking(move || radmin::allow_firewall(&dir)).await.map_err(|e| e.to_string())?
}

/// Segredo de dono do servidor, para o frontend autenticar as rotas de dono que
/// ele mesmo chama (link de convite e endereço de conexão personalizados).
#[tauri::command]
fn get_owner_secret(short_code: String) -> String {
    owner_secret::get_or_create(&short_code)
}

/// Regenera o shortCode de um servidor na API Central (ex.: código vazou
/// publicamente). Diferente das demais operações de sincronização, NÃO passa
/// pela fila de retry em segundo plano: quem decide o novo código é sempre o
/// Worker (mesma checagem de colisão do cadastro inicial via genCode), então
/// só faz sentido considerar a troca concluída depois de uma resposta
/// síncrona bem-sucedida — enfileirar isso pra retry silencioso arriscaria
/// gerar múltiplos códigos novos a cada tentativa sem o chamador saber qual
/// "venceu". Em caso de falha, retorna Err para a UI decidir se tenta de novo,
/// em vez de mudar qualquer estado local.
#[tauri::command]
async fn regenerate_server_code(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    short_code: String,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, &format!("[SYNC] regenerate_server_code: short_code={}", short_code));

    let url = format!("{}/api/v1/servers/{}/regenerate-code", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = with_owner(client.post(&url), &short_code)
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;

    let status = response.status();
    let body: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status, body));
    }

    let new_short_code = body.get("data").and_then(|d| d.get("shortCode")).and_then(|v| v.as_str())
        .ok_or_else(|| tr!("err.noNewShortCode"))?
        .to_string();

    // O segredo do dono acompanha o servidor para o codigo novo (a API move o hash).
    owner_secret::set(&new_short_code, &owner_secret::get_or_create(&short_code));
    owner_secret::remove(&short_code);

    // Se este era o servidor ativo (hospedando agora), atualiza a referência em
    // memória — sem isso, heartbeats e o shutdown gracioso continuariam
    // reportando o código antigo, que a API acabou de invalidar.
    {
        let mut active = state.active_short_code.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_deref() == Some(short_code.as_str()) {
            *active = Some(new_short_code.clone());
        }
    }

    log_to_file(&app, &format!("[SYNC] Código regenerado: {} -> {}", short_code, new_short_code));
    Ok(serde_json::json!({ "success": true, "shortCode": new_short_code }))
}

// ============================================================
// WAKE-ON-DEMAND — modo de espera + auto-shutdown (Cubicase Plus)
// ============================================================
// Enquanto armado, este host manda uma heartbeat leve de "sleeping" pro
// Worker a cada poucos segundos (send_sleep_heartbeat) SEM subir Java nem a
// rede P2P — só quando a resposta trouxer wakeRequested:true (um
// convidado pediu pra entrar, ver POST /servers/{sc}/wake no Worker) é que
// wake_from_sleep sobe os dois de verdade. O auto-shutdown por inatividade
// mora dentro do loop de heartbeat "online" já existente (ver mais abaixo,
// perto de `sm.send_heartbeat`) — ele já lê a contagem de jogadores a cada
// tick, então só precisava de um contador extra.
//
// Importante: instalação de JRE é só em TypeScript (src/lib/jre.ts) — uma
// task em segundo plano no Rust não tem como instalar Java sozinha. Por
// isso arm_wake_on_demand recusa armar se o `java_path` recebido não
// existir no disco: o host precisa ter iniciado esse servidor manualmente
// (e portanto já ter o Java instalado) pelo menos uma vez antes.

/// Tudo que `wake_from_sleep` precisa pra registrar e subir o servidor de
/// verdade, capturado uma vez no momento de armar — evita qualquer leitura
/// de arquivo (cubicase-meta.json) a partir de uma task em segundo plano; o
/// frontend já tem esses campos carregados quando o host liga o recurso.
#[derive(Clone)]
struct WakeOnDemandConfig {
    short_code: String,
    server_dir: String,
    java_path: String,
    ram_gb: u32,
    server_jar_name: Option<String>,
    launch_args_dir: Option<String>,
    idle_timeout_minutes: u32,
    name: String,
    version: String,
    server_type: String,
    description: String,
    forge_version: Option<String>,
    mod_loader_version: Option<String>,
}

impl WakeOnDemandConfig {
    /// O despertar usa o MESMO orquestrador do botão "Iniciar" (hosting.rs) — a
    /// porta é lida do server.properties lá, na hora de subir.
    fn to_hosting_config(&self) -> hosting::HostingConfig {
        hosting::HostingConfig {
            name: self.name.clone(),
            version: self.version.clone(),
            server_type: self.server_type.clone(),
            description: self.description.clone(),
            forge_version: self.forge_version.clone(),
            mod_loader_version: self.mod_loader_version.clone(),
            short_code: self.short_code.clone(),
            server_dir: self.server_dir.clone(),
            java_path: self.java_path.clone(),
            ram_gb: self.ram_gb,
            server_jar_name: self.server_jar_name.clone(),
            launch_args_dir: self.launch_args_dir.clone(),
        }
    }
}

/// Heartbeat direta (fora da fila de retry — ver execute_heartbeat) contra
/// POST /servers/{sc}/heartbeat, devolvendo o corpo parseado em vez de
/// descartá-lo: é dali que vem `wakeRequested`, que o loop de espera precisa
/// ler a cada tick.
async fn send_sleep_heartbeat(short_code: &str, status: &str) -> Result<serde_json::Value, String> {
    let url = format!("{}/api/v1/servers/{}/heartbeat", API_BASE_URL, short_code);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = with_owner(client.post(&url), short_code)
        .json(&serde_json::json!({ "status": status, "currentPlayers": 0 }))
        .send()
        .await
        .map_err(|e| tr!("err.connectionFailed", error = e))?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(body.get("data").cloned().unwrap_or_else(|| serde_json::json!({})))
}

/// Sobe o servidor de verdade a partir do modo de espera, pelo MESMO
/// orquestrador do botão "Iniciar" (hosting::begin_hosting): Minecraft e rede
/// em paralelo, rede com retry/backoff sem derrubar o Minecraft, supervisão e
/// parada na ordem certa. `Err` (Java sumiu, convidado de outro servidor, pasta
/// removida…) NÃO é engolido: o loop de espera registra e segue tentando.
async fn wake_from_sleep(app: tauri::AppHandle, cfg: Arc<WakeOnDemandConfig>) -> Result<(), String> {
    log_to_file(&app, &format!("[WakeOnDemand] Acordando servidor {}...", cfg.short_code));
    hosting::begin_hosting(app, cfg.to_hosting_config(), false, false).await
}
/// Task solta que manda a heartbeat de espera em loop até: (a) receber
/// wakeRequested:true, ou (b) `generation` não bater mais com
/// `wake_loop_generation` (foi desarmado, ou um novo ciclo de espera/wake
/// começou depois deste) — o jeito já usado neste arquivo (ver
/// `minecraft_stop_requested`/`network_stop_requested`) de sinalizar "pare"
/// pra uma task sem guardar um JoinHandle em lugar nenhum.
// 20s (não 6s, como na primeira versão): cada tick é uma escrita no KV do
// Worker (ver handleHeartbeat), e o KV do Cloudflare é feito pra pouca
// escrita — um intervalo curto demais, multiplicado por vários servidores
// armados o dia todo, estoura a cota diária de escrita da conta inteira
// (já aconteceu: ver incidente de 2026-09-14, API inteira fora do ar por
// KV put() limit exceeded). 20s ainda é rápido o bastante pra não atrasar
// perceptivelmente o "acordar" (o boot do Java/malha já leva bem mais que
// isso), mas reduz a escrita em ~3x.
const SLEEPING_HEARTBEAT_INTERVAL_SECS: u64 = 20;

fn spawn_sleeping_loop(app: tauri::AppHandle, cfg: Arc<WakeOnDemandConfig>, generation: u64) {
    tauri::async_runtime::spawn(async move {
        loop {
            if app.state::<AppState>().wake_loop_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            match send_sleep_heartbeat(&cfg.short_code, "sleeping").await {
                Ok(data) => {
                    if data.get("wakeRequested").and_then(|v| v.as_bool()) == Some(true) {
                        log_to_file(&app, &format!("[WakeOnDemand] Pedido de despertar recebido para {}.", cfg.short_code));
                        // Roda em uma task própria (com JoinHandle) em vez de só
                        // `.await` direto: se `wake_from_sleep` (ou qualquer coisa
                        // que ela chama, incluindo start_network_node/
                        // start_minecraft_server) der panic — ex.: um
                        // `.lock().unwrap_or_else(|e| e.into_inner())` em mutex poisoned — o panic dentro de
                        // uma task solta comum vai para o stderr, que builds de
                        // release sem console nenhum simplesmente descartam:
                        // pareceria com esta task "travando" pra sempre, sem
                        // log nenhum, exatamente o sintoma reportado em produção
                        // (só um F5 no app, que roda tudo num contexto novo,
                        // "destravava"). Assim, pelo menos o panic fica registrado.
                        match tauri::async_runtime::spawn(wake_from_sleep(app.clone(), cfg.clone())).await {
                            // Dali em diante quem cuida é o supervisor da hospedagem.
                            Ok(Ok(())) => return,
                            // Falhou ao acordar (Java removido, este PC está como
                            // Convidado de outro servidor…): continua em espera e
                            // tenta de novo no próximo pedido, em vez de ficar
                            // preso em "sleeping" sem ninguém tentando nada.
                            Ok(Err(e)) => log_to_file(&app, &format!("[WakeOnDemand] Falha ao acordar: {}", e)),
                            Err(join_err) => log_to_file(&app, &format!("[WakeOnDemand] wake_from_sleep PANICOU: {:?}", join_err)),
                        }
                    }
                }
                Err(e) => {
                    log_to_file(&app, &format!("[WakeOnDemand] Heartbeat de espera falhou: {}", e));
                }
            }
            tokio::time::sleep(Duration::from_secs(SLEEPING_HEARTBEAT_INTERVAL_SECS)).await;
        }
    });
}

/// Arma o wake-on-demand pra um servidor: valida Java já instalado, desarma
/// qualquer outro servidor armado (só um processo de rede/MC por vez nesta
/// instalação), guarda a config e sobe o loop de espera.
#[tauri::command]
async fn arm_wake_on_demand(
    app: tauri::AppHandle,
    server_dir: String,
    short_code: String,
    java_path: String,
    ram_gb: u32,
    // Mantido só para não quebrar o contrato do comando: a porta é lida do
    // server.properties pelo orquestrador na hora de subir.
    local_port: u16,
    server_jar_name: Option<String>,
    launch_args_dir: Option<String>,
    idle_timeout_minutes: u32,
    name: String,
    version: String,
    server_type: String,
    description: String,
    forge_version: Option<String>,
    mod_loader_version: Option<String>,
) -> Result<(), String> {
    let _ = local_port;
    if !std::path::Path::new(&java_path).exists() {
        return Err(tr!("err.wakeNoJava"));
    }

    disarm_wake_on_demand(app.clone()).await?;
    // Armar de novo é uma escolha explícita de ter a espera ligada.
    hosting::clear_wake_paused(&app);

    let cfg = Arc::new(WakeOnDemandConfig {
        short_code: short_code.clone(),
        server_dir,
        java_path,
        ram_gb,
        server_jar_name,
        launch_args_dir,
        idle_timeout_minutes,
        name,
        version,
        server_type,
        description,
        forge_version,
        mod_loader_version,
    });

    let generation = {
        let state = app.state::<AppState>();
        *state.wake_on_demand.lock().unwrap_or_else(|e| e.into_inner()) = Some(cfg.clone());
        state.wake_loop_generation.fetch_add(1, Ordering::SeqCst) + 1
    };

    log_to_file(&app, &format!("[WakeOnDemand] Armado para {} (timeout: {}min)", short_code, idle_timeout_minutes));

    // Armar com o servidor JÁ rodando (ligado à mão): não anunciar "sleeping" à
    // API (apagaria o status real) nem abrir o loop de espera — quando a sessão
    // terminar, o orquestrador volta para a espera sozinho (hosting.rs).
    if hosting::session_active(&app) {
        return Ok(());
    }

    // Heartbeat imediata — o convidado não precisa esperar o primeiro tick pra ver "sleeping".
    if let Err(e) = send_sleep_heartbeat(&short_code, "sleeping").await {
        log_to_file(&app, &format!("[WakeOnDemand] Heartbeat inicial de espera falhou: {}", e));
    }

    spawn_sleeping_loop(app, cfg, generation);
    Ok(())
}

/// Desarma o wake-on-demand. Nunca derruba uma sessão já hospedando de
/// verdade (só impede reentrar em modo de espera depois que ela terminar) —
/// é o que permite "assinatura venceu no meio de uma sessão" deixar essa
/// sessão terminar normalmente em vez de expulsar todo mundo na hora.
#[tauri::command]
async fn disarm_wake_on_demand(app: tauri::AppHandle) -> Result<(), String> {
    let (old_cfg, is_hosting_now) = {
        let state = app.state::<AppState>();
        state.wake_loop_generation.fetch_add(1, Ordering::SeqCst); // invalida qualquer loop de espera rodando
        let old = state.wake_on_demand.lock().unwrap_or_else(|e| e.into_inner()).take();
        let hosting = state.active_network_mode.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            || hosting::session_active(&app);
        (old, hosting)
    };

    // Só manda a heartbeat final "offline" se ainda estava na fase de espera —
    // se já tinha acordado e está hospedando de verdade, as transições normais
    // de status do MC (report_mc_status) já cobrem isso.
    if let Some(cfg) = old_cfg {
        if !is_hosting_now {
            if let Err(e) = send_sleep_heartbeat(&cfg.short_code, "offline").await {
                log_to_file(&app, &format!("[WakeOnDemand] Heartbeat final de desarme falhou: {}", e));
            }
        }
    }
    // Sem wake-on-demand não há espera a pausar: limpa a marca e avisa a UI.
    hosting::clear_wake_paused(&app);
    Ok(())
}

/// Chamado pelo botão "Manter ligado" do aviso de desligamento por
/// inatividade — zera o contador no próximo tick do loop de heartbeat
/// "online" (ver mais abaixo).
#[tauri::command]
fn cancel_idle_shutdown(app: tauri::AppHandle) {
    app.state::<AppState>().idle_shutdown_reset_requested.store(true, Ordering::SeqCst);
}

// As antigas sync_create_session/sync_update_session/sync_delete_session/
// sync_send_heartbeat foram removidas: eram um sistema paralelo de heartbeat
// (SessionEntity simples, sem Tailscale) que a UI mantinha via timer JS. O
// ciclo de vida real agora é o ConnectionSession (ver session_manager.rs),
// conduzido pelo Rust a partir dos eventos do sidecar em start_network_node —
// marca "online" localmente quando o P2P conecta e encerra a sessão no fim
// (ver stop_network_node_internal e graceful_shutdown_and_exit). Os endpoints
// legados que essas funções chamavam (`/sessions`, PATCH via heartbeat) já
// nem existem mais no Worker. `execute_create_session`/`execute_update_session`/
// `execute_delete_session`/`execute_heartbeat` continuam existindo só para não
// quebrar a desserialização de operações já enfileiradas por instalações
// antigas — nada novo os enfileira mais.

/// Retorna o estado atual da fila de sincronização.
#[tauri::command]
async fn get_sync_queue_status(
    app: tauri::AppHandle,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
) -> Result<serde_json::Value, String> {
    let queue = load_sync_queue(&app);
    let t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
    
    Ok(serde_json::json!({
        "pendingOperations": queue.operations.len(),
        "operations": queue.operations.iter().map(|op| {
            serde_json::json!({
                "id": op.id,
                "type": format!("{:?}", op.op_type),
                "retryCount": op.retry_count,
                "createdAt": op.created_at,
                "lastAttempt": op.last_attempt,
            })
        }).collect::<Vec<_>>(),
        "telemetry": {
            "totalSyncAttempts": t.total_sync_attempts,
            "totalSyncSuccess": t.total_sync_success,
            "totalSyncFailures": t.total_sync_failures,
            "totalRetries": t.total_retries,
            "pendingOperations": t.pending_operations,
            "failedOperations": t.failed_operations,
            "avgResponseTimeMs": t.avg_response_time_ms,
            "lastSyncTime": t.last_sync_time,
            "apiAvailable": t.api_available,
        },
    }))
}

/// Força o processamento imediato da fila de sincronização.
#[tauri::command]
async fn force_sync_now(
    app: tauri::AppHandle,
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
) -> Result<serde_json::Value, String> {
    log_to_file(&app, "[SYNC] force_sync_now: Processando fila imediatamente...");
    process_sync_queue(app.clone(), telemetry.inner().clone()).await;
    
    let queue = load_sync_queue(&app);
    Ok(serde_json::json!({
        "success": true,
        "remainingOperations": queue.operations.len(),
    }))
}

/// Retorna as métricas de telemetria operacional.
#[tauri::command]
async fn get_sync_telemetry(
    telemetry: tauri::State<'_, Arc<Mutex<SyncTelemetry>>>,
) -> Result<serde_json::Value, String> {
    let t = telemetry.lock().unwrap_or_else(|e| e.into_inner());
    Ok(serde_json::json!({
        "totalSyncAttempts": t.total_sync_attempts,
        "totalSyncSuccess": t.total_sync_success,
        "totalSyncFailures": t.total_sync_failures,
        "totalRetries": t.total_retries,
        "pendingOperations": t.pending_operations,
        "failedOperations": t.failed_operations,
        "avgResponseTimeMs": t.avg_response_time_ms,
        "lastSyncTime": t.last_sync_time,
        "apiAvailable": t.api_available,
    }))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Shutdown gracioso completo: para o servidor Minecraft, encerra o sidecar
/// de rede, notifica a API Central e então finaliza o processo do app de vez.
/// Só é chamado a partir do "Sair" do tray — fechar a janela (X) agora apenas
/// esconde o app para o system tray, mantendo servidor e rede mesh no ar.
/// Apaga restos de versões anteriores: arquivos tsnet_*.json do AppData (configs temporárias do
/// sidecar do Tailscale, que guardavam uma auth key). A versão atual não cria mais nenhum.
fn remove_stale_sidecar_configs(data_dir: &std::path::Path) {
  if let Ok(entries) = std::fs::read_dir(data_dir) {
    for entry in entries.flatten() {
      let name = entry.file_name().to_string_lossy().to_string();
      if name.starts_with("tsnet_") && name.ends_with(".json") {
        let _ = std::fs::remove_file(entry.path());
      }
    }
  }
}

async fn graceful_shutdown_and_exit(app: tauri::AppHandle) {
  log_to_file(&app, "=== SHUTDOWN GRACIOSO (Sair pelo tray) ===");

  // 1. Encerrar servidor Minecraft se ainda estiver rodando
  {
    let state_ref = app.state::<AppState>();
    state_ref.minecraft_stop_requested.store(true, Ordering::SeqCst);

    let has_stdin = {
      let mut stdin_guard = state_ref.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(ref mut stdin) = *stdin_guard {
        let _ = stdin.write_all(b"stop\r\n"); // \r\n — ver comentário em stop_minecraft_server_internal
        let _ = stdin.flush();
        true
      } else {
        false
      }
    };

    if has_stdin {
      log_to_file(&app, "[SHUTDOWN] Comando stop enviado ao servidor Minecraft. Aguardando até 60s (salvando o mundo)...");
      // Aguarda até 60 segundos pelo servidor fechar: mundos grandes/com mods levam mais
      // que 5 s para salvar, e matar o Java no meio do save corrompe chunks/level.dat.
      for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let still_running = {
          let mut guard = state_ref.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
          if let Some(ref mut child) = *guard {
            matches!(child.try_wait(), Ok(None))
          } else {
            false
          }
        };
        if !still_running { break; }
      }

      // Forçar kill se ainda estiver rodando
      let mut guard = state_ref.minecraft_process.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(ref mut child) = *guard {
        if matches!(child.try_wait(), Ok(None)) {
          log_to_file(&app, "[SHUTDOWN] Forçando kill do servidor Minecraft.");
          // Ver comentário equivalente em stop_minecraft_server_internal:
          // o processo rastreado é o cmd.exe que envolve o Java.
          if let Some(pid) = child.process_id() {
            job_object::kill_process_tree(pid);
          }
          let _ = child.kill();
        }
      }
      *guard = None;
      *state_ref.minecraft_stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
  }

  // 2. Parar o sidecar de rede
  {
    let state_ref = app.state::<AppState>();
    let mut process = state_ref.sidecar_process.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(child) = process.take() {
      log_to_file(&app, "[SHUTDOWN] Encerrando sidecar de rede.");
      let _ = child.kill();
    }
  }

  // 3. Limpar restos de configs antigas do sidecar do Tailscale (versões anteriores)
  if let Ok(data_dir) = app.path().app_local_data_dir() {
    remove_stale_sidecar_configs(&data_dir);
  }

  // 4. Encerrar a ConnectionSession ativa (se houver). Best-effort: não deve travar o fechamento
  // em caso de rede lenta/indisponível (ver session_manager::cleanup).
  {
    let sm_opt = {
      let state_ref = app.state::<AppState>();
      let taken = state_ref.active_session_manager.lock().unwrap_or_else(|e| e.into_inner()).take();
      taken
    };
    if let Some(sm) = sm_opt {
      log_to_file(&app, "[SHUTDOWN] Encerrando ConnectionSession ativa...");
      sm.cleanup().await;
      log_to_file(&app, "[SHUTDOWN] ConnectionSession encerrada.");
    }
  }

  log_to_file(&app, "[SHUTDOWN] Cleanup concluído. Encerrando processo.");
  app.exit(0);
}

/// Invocado pelo frontend quando o usuário escolhe "Fechar tudo" no modal
/// exibido ao clicar no X da janela (ver on_window_event mais abaixo e o
/// evento "close-requested"). Mesmo caminho de shutdown gracioso do "Sair"
/// no menu do tray.
#[tauri::command]
async fn quit_app_fully(app: tauri::AppHandle) {
  let already_shutting_down = {
    let state_ref = app.state::<AppState>();
    state_ref.is_shutting_down.swap(true, Ordering::SeqCst)
  };
  if !already_shutting_down {
    graceful_shutdown_and_exit(app).await;
  }
}

/// Invocado pelo frontend quando o usuário escolhe "Manter em segundo plano"
/// no modal de fechamento: só esconde a janela para o tray, sem tocar no
/// servidor Minecraft nem na rede mesh.
#[tauri::command]
fn hide_window_to_tray(window: tauri::WebviewWindow) {
  // Esconde e avisa o WebView2 (ver webview_power.rs): sem isso ele continua desenhando por trás.
  webview_power::hide_main(window.app_handle());
}

pub fn run() {
  // Sem o WebView2 a janela nem abre (e o erro padrão é só "Could not find the WebView2 Runtime", em inglês):
  // avisa antes, de forma clara, com a opção de baixar. Ver webview_check.rs.
  if !webview_check::ensure_webview2() {
    return;
  }
  let registry = Arc::new(ServerRegistry {
      entries: Mutex::new(BTreeMap::new()),
  });
  
  let telemetry = Arc::new(Mutex::new(SyncTelemetry::default()));

  // Compartilhados entre AppState (escrito por sync_register_server, em
  // processo) e a thread do servidor HTTP do registro (lida via mesh, por um
  // convidado) — identificam qual servidor local este host está servindo
  // agora. Criados aqui, antes do AppState, porque a thread HTTP é iniciada
  // antes do app Tauri existir (não há AppHandle disponível ainda).
  let active_short_code: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
  let active_server_dir: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

  // Iniciar servidor HTTP de registro em background
  start_registry_http_server(registry.clone(), active_short_code.clone(), active_server_dir.clone());
  // Cópias para o supervisor do Radmin (iniciado no setup, quando já existe um AppHandle).
  let (radmin_registry, radmin_codes, radmin_dirs) = (registry.clone(), active_short_code.clone(), active_server_dir.clone());
  
  // Iniciar motor de sincronização periódico (a cada 30 segundos)
  let telemetry_clone = telemetry.clone();
  
  tauri::Builder::default()
    // Precisa ser o primeiro plugin registrado (exigência do próprio plugin no
    // Windows). Se o usuário tentar abrir uma nova instância enquanto a atual
    // ainda está viva no system tray (janela fechada, mas processo rodando),
    // esse callback roda NA INSTÂNCIA JÁ ABERTA: só reexibimos a janela dela
    // em vez de deixar um segundo processo subir.
    .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
      // Durante a abertura (splash) a principal ainda está escondida de propósito: não a mostra por fora.
      if !splash::is_showing(app) {
        webview_power::show_main(app);
      }
      // Se a segunda instância foi disparada por um deep link (login via
      // navegador — ver docs/entrar/), repassa a URL pro frontend em vez de
      // deixar o clique se perder; a instância nova encerra sozinha logo em
      // seguida, só esta sobrevive.
      let deep_link = args.iter().find(|a| a.starts_with("cubicase://"));
      // Só o tamanho e o esquema vão para o .log: a URL carrega tokens de sessão.
      log_to_file(app, &format!(
        "[AUTH] Segunda instância repassou {} argumento(s); deep link {}.",
        args.len(),
        match deep_link { Some(u) => format!("recebido ({} caracteres)", u.len()), None => "ausente".to_string() }
      ));
      if let Some(url) = deep_link {
        let _ = app.emit("deep-link-received", url.clone());
      }
    }))
    .plugin(tauri_plugin_deep_link::init())
    .plugin(tauri_plugin_shell::init())
    .plugin(tauri_plugin_os::init())
    .plugin(tauri_plugin_fs::init())
    .plugin(tauri_plugin_http::init())
    .plugin(tauri_plugin_dialog::init())
    .plugin(tauri_plugin_notification::init())
    .plugin(tauri_plugin_process::init())
    .plugin(tauri_plugin_updater::Builder::new().build())
    .setup(move |app| {
      // Segredos de dono dos servidores (ver owner_secret.rs) - precisa estar carregado
      // antes de o motor de sync e o painel comecarem a falar com a API.
      if let Ok(dir) = app.path().app_local_data_dir() {
        owner_secret::init(&dir);
        // Nenhum sidecar está vivo no boot: sobras de execuções que terminaram à força.
        remove_stale_sidecar_configs(&dir);
      }
      if cfg!(debug_assertions) {
        app.handle().plugin(
          tauri_plugin_log::Builder::default()
            .level(log::LevelFilter::Info)
            .build(),
        )?;
      }

      // Registro em runtime do esquema `cubicase://` (login via navegador —
      // ver docs/entrar/). No Windows/Linux o instalador já grava essa
      // associação (ver `deep-link.desktop.schemes` no tauri.conf.json), mas
      // builds de dev/portáteis não passam pelo instalador, então registramos
      // aqui também. No macOS a associação vem só do Info.plist (mesma config),
      // não há registro em runtime.
      #[cfg(any(windows, target_os = "linux"))]
      {
        let _ = app.deep_link().register("cubicase");
      }

      // Limpar operações obsoletas da fila (que usavam PATCH /sessions, agora inexistente)
      // e operações com mais de 5 tentativas para não poluir a fila com lixo
      {
        let mut queue = load_sync_queue(app.handle());
        let before = queue.operations.len();
        queue.operations.retain(|op| {
          // Remover UpdateSession antigos (que tentavam PATCH /sessions - endpoint removido)
          if op.op_type == SyncOperationType::UpdateSession && op.retry_count >= 1 {
            return false;
          }
          // Remover Heartbeat com retry_count >= 3 (provavelmente sessão não existe)
          if op.op_type == SyncOperationType::Heartbeat && op.retry_count >= 3 {
            return false;
          }
          true
        });
        let removed = before - queue.operations.len();
        if removed > 0 {
          log_to_file(app.handle(), &format!("[SYNC] Cleanup: {} operações obsoletas removidas da fila.", removed));
        }
        save_sync_queue(app.handle(), &queue);
      }
      
      // Iniciar o motor de sincronização periódico (a cada 30 segundos)
      let app_handle = app.handle().clone();
      let telemetry = telemetry_clone.clone();
      tauri::async_runtime::spawn(async move {
        loop {
          tokio::time::sleep(Duration::from_secs(30)).await;
          process_sync_queue(app_handle.clone(), telemetry.clone()).await;
        }
      });

      // Painel Web Remoto (Cubicase Plus) — ver plans/remote-web-panel-plan.md
      // e panel_agent.rs. Sem custo se não houver dispositivo pareado ainda
      // (fica só verificando a cada alguns segundos).
      panel_agent::spawn_panel_agent(app.handle().clone());
      start_radmin_supervisor(app.handle().clone(), radmin_registry.clone(), radmin_codes.clone(), radmin_dirs.clone());

      // --- System tray ---
      // Fechar a janela (X) pergunta ao usuário (via modal no frontend, ver
      // on_window_event) se quer fechar tudo ou só minimizar; o tray é o que
      // fica visível pra voltar ao app ou sair de vez quando ele minimiza.
      // Os itens ficam guardados em estado gerenciado para o comando set_locale
      // poder retraduzi-los quando o usuário troca o idioma do app.
      let show_item = MenuItem::with_id(app, "show", tr!("tray.show"), true, None::<&str>)?;
      let quit_item = MenuItem::with_id(app, "quit", tr!("tray.quit"), true, None::<&str>)?;
      let tray_menu = MenuBuilder::new(app)
        .item(&show_item)
        .separator()
        .item(&quit_item)
        .build()?;
      app.manage(TrayMenuItems { show: show_item, quit: quit_item });

      TrayIconBuilder::new()
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("Cubicase")
        .menu(&tray_menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
          match event.id().as_ref() {
            "show" => {
              if !splash::is_showing(app) {
                webview_power::show_main(app);
              }
            }
            "quit" => {
              let state_ref = app.state::<AppState>();
              // swap garante que o cleanup só roda uma vez mesmo se o usuário
              // clicar "Sair" mais de uma vez rapidamente.
              if !state_ref.is_shutting_down.swap(true, Ordering::SeqCst) {
                let app_clone = app.clone();
                tauri::async_runtime::spawn(graceful_shutdown_and_exit(app_clone));
              }
            }
            _ => {}
          }
        })
        .on_tray_icon_event(|tray, event| {
          // Clique esquerdo no ícone reabre a janela (padrão de apps como
          // Discord/Steam), sem precisar abrir o menu do tray.
          if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            let app = tray.app_handle();
            if !splash::is_showing(app) {
              webview_power::show_main(app);
            }
          }
        })
        .build(app)?;

      // Abertura animada (ou, se desligada, a principal já): ver splash.rs.
      splash::setup(app.handle());
      // Confere atualização de 4 em 4 horas mesmo com a janela escondida (ver update_watch.rs).
      update_watch::start(app.handle().clone());

      Ok(())
    })
    .manage(splash::SplashState::default())
    .manage(AppState {
        active_short_code: active_short_code.clone(),
        active_server_dir: active_server_dir.clone(),
        ..Default::default()
    })
    .manage(registry)
    .manage(telemetry)
    .invoke_handler(tauri::generate_handler![
       console_buffer::get_console_since, notifier::set_notification_prefs, auto_backup::set_auto_backup_settings, auto_backup::auto_backup_busy, splash::get_startup_state,
       splash::set_startup_state,
       splash::splash_done,
       splash::is_splash_enabled,
       splash::set_splash_enabled,
       set_locale,
       start_network_node,
       set_account_token,
       stop_network_node,
       add_minecraft_server_entry,
       find_installed_minecraft_versions,
       prepare_launcher_profile,
       open_minecraft_launcher,
       download_server_jar,
       extract_jre_zip,
       download_mod_file,
       compute_file_sha1,
       list_local_server_mods,
       copy_local_mod_file,
       start_minecraft_server,
       run_forge_installer,
       run_fabric_client_installer,
       run_forge_client_installer,
       stop_minecraft_server,
       send_minecraft_command,
       get_system_status,
       get_total_memory,
       read_server_properties,
       write_server_properties,
       set_server_icon,
       get_server_icon,
       remove_server_icon,
       update_server_registry,
       remove_server_registry,
       discover_server,
       // Comandos de gerenciamento de mods e mundo
       list_mods,
       toggle_mod,
       delete_mod,
       open_path_in_explorer,
       grant_server_dirs,
       upgrade::begin_server_upgrade,
       upgrade::end_server_upgrade,
       upgrade::estimate_server_backup,
       upgrade::backup_server_full,
       upgrade::commit_server_upgrade,
       perf::get_perf_state,
       probe_folder_write,
       storage_dirs::get_servers_root,
       firewall::prewarm_firewall,
       firewall::firewall_status,
       firewall::allow_firewall,
       backups_dir::get_backups_settings,
       backups_dir::set_backups_root,
       backups_dir::rename_server_backups,
       worlds::list_worlds,
       worlds::set_active_world,
       worlds::create_new_world,
       worlds::list_datapacks,
       worlds::toggle_datapack,
       worlds::delete_datapack,
       worlds::inspect_world_zip,
       worlds::import_world_zip,
       server_inspect::inspect_server_folder_cmd,
       list_world_backups,
       backup_world,
       restore_world_backup,
       delete_world_backup,
       world_last_modified,
       reset_world,
       // Comandos de gerenciamento de jogadores (whitelist/ops/banidos)
       list_whitelist,
       add_whitelist_player,
       remove_whitelist_player,
       list_ops,
       add_op,
       remove_op,
       list_banned_players,
       ban_player,
       pardon_player,
       list_banned_ips,
       ban_ip,
       pardon_ip,
       // Pacotes .cubicase (exportar/importar servidor)
       pack::pack_preflight,
       pack::pack_export,
       pack::pack_read,
       pack::pack_import,
       pack::pack_cancel,
       pack::pack_cleanup_stale,
       hosting::start_hosting,
       hosting::stop_hosting,
       hosting::retry_hosting_network,
       hosting::get_hosting_status,
       hosting::resume_wake_standby,
       // Comandos de import de modpacks (CurseForge/Modrinth)
       read_modpack_manifest,
       extract_modpack_overrides,
       mod_identity::read_mod_identities,
       guest_content::list_local_guest_content,
       pack::free_disk_bytes,
       guest_content::add_guest_content_file,
       guest_content::remove_guest_content_file,
       fetch_radmin_content_list,
       fetch_p2p_list,
       mod_identity::read_jar_identity,
       mod_identity::install_staged_mod,
       // Comandos de sincronização com API Central
       sync_register_server,
       register_server_now,
       sync_update_server,
       sync_delete_server,
       regenerate_server_code,
       get_owner_secret,
       get_radmin_status,
       radmin_winget_available,
       install_radmin,
       radmin_probe,
       fetch_radmin_mods_list,
       radmin_firewall_ok,
       allow_radmin_firewall,
       arm_wake_on_demand,
       disarm_wake_on_demand,
       cancel_idle_shutdown,
       get_sync_queue_status,
       force_sync_now,
       get_sync_telemetry,
       quit_app_fully,
       hide_window_to_tray,
    ])
    .on_window_event(|window, event| {
      // Fechar a janela (X) não decide mais sozinho: a decisão (fechar tudo
      // ou minimizar pro tray) fica com o usuário. Sempre prevenimos o close
      // padrão e pedimos pro frontend mostrar um modal perguntando o que
      // fazer; a escolha chega de volta via os comandos quit_app_fully /
      // hide_window_to_tray acima (ver CloseAppModal no frontend).
      // Só a janela principal pergunta. Outras (a de abertura/splash, fechada por splash::finish) fecham normalmente:
      // sem este filtro, fechar o splash emitia "close-requested" e a principal abria o modal de fechar sozinha.
      if window.label() != "main" {
        return;
      }
      if let tauri::WindowEvent::CloseRequested { api, .. } = event {
        api.prevent_close();
        let _ = window.emit("close-requested", ());
      }
    })
    .run(tauri::generate_context!())
    .expect("error while running tauri application");
}
