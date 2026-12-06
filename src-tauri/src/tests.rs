// ============================================================
// Testes automatizados do backend
// ============================================================
// Cobre a lógica com mais risco de regressão silenciosa: gerenciamento de
// jogadores (whitelist/ops/banidos), backup/restauração de mundo, parsing de
// server.properties, detecção de erros conhecidos do Minecraft/sidecar, e o
// cálculo de UUID offline (que precisa bater exatamente com o algoritmo do
// próprio Minecraft, ou bans/whitelist por UUID silenciosamente não fazem
// efeito nenhum).
//
// Roda com `cargo test` (ou `npm run test:backend`, que já usa --quiet pra
// não poluir o console). Tudo aqui é local — sem rede, sem AppHandle, sem
// subir o app de verdade — só arquivos temporários descartados no final de
// cada teste.
// ============================================================

use super::*;
use std::fs;
use tempfile::TempDir;

// ------------------------------------------------------------
// Helpers
// ------------------------------------------------------------

fn server_dir(tmp: &TempDir) -> String {
    tmp.path().to_string_lossy().to_string()
}

fn write_properties(tmp: &TempDir, content: &str) {
    fs::write(tmp.path().join("server.properties"), content).unwrap();
}

fn make_world(tmp: &TempDir, level_name: &str, suffix: &str) -> std::path::PathBuf {
    let dir = tmp.path().join(format!("{}{}", level_name, suffix));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Pasta de backups "externa" pros testes — só precisa ser DIFERENTE de
/// server_dir (que é `tmp.path()`) pra validar de verdade que backup_world/
/// restore_world_backup/delete_world_backup/list_world_backups usam o
/// parâmetro `backups_dir` recebido em vez de assumir `{server_dir}/backups`
/// (o comportamento antigo, antes de backups passarem a viver fora da pasta
/// do servidor — ver getBackupsDir no lado TS).
fn backups_dir_for(tmp: &TempDir) -> String {
    tmp.path().join("_external_backups").to_string_lossy().to_string()
}

/// O comando `backup_world` agora recebe um `AppHandle` (para avisar a interface do começo e do fim), e os testes
/// não têm app de verdade: este atalho faz o mesmo backup sem o aviso, pela mesma rotina de criação do zip.
async fn backup_world(server_dir: String, backups_dir: String) -> Result<BackupInfo, String> {
    create_world_backup(&server_dir, &backups_dir, "")
}

/// Constrói um `tauri::State<AppState>` de teste SEM precisar de um app Tauri
/// de verdade (nem de `tauri::test::mock_app()`/feature "test", que nesta
/// máquina quebra o próprio binário de teste no link — STATUS_ENTRYPOINT_NOT_FOUND,
/// provavelmente puxando uma dependência de webview/runtime incompatível).
///
/// `tauri::State<'r, T>` é definido como uma tupla de um campo só (`&'r T`) —
/// mesmo layout de memória de uma referência comum — e não carrega nenhum
/// parâmetro de Runtime, então não há diferença nenhuma entre um State obtido
/// de um app de verdade e um construído assim; só o construtor público não
/// existe fora do crate `tauri` (o campo da tupla é privado). Usado só em
/// `#[cfg(test)]`. NÃO serve pra testar nada que dependa de AppHandle/janela
/// de verdade (outro problema, não resolvido por aqui — ver decisão da sessão
/// de 2026-09-28 sobre o harness de lifecycle do MC).
fn state_from(app_state: &AppState) -> tauri::State<'_, AppState> {
    unsafe { std::mem::transmute::<&AppState, tauri::State<'_, AppState>>(app_state) }
}

/// Spawna um processo curto e inofensivo (alguns segundos, sem tocar em
/// arquivo nenhum) só para simular "servidor Minecraft rodando" em
/// `state.minecraft_process` nos testes da trava `ensure_mc_server_stopped` —
/// não é um Java de verdade, só precisa estar vivo (`try_wait() == Ok(None)`)
/// no instante em que o teste checa a trava.
fn spawn_fake_running_process() -> Box<dyn portable_pty::Child + Send> {
    let pty_system = portable_pty::native_pty_system();
    let pty_pair = pty_system
        .openpty(portable_pty::PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 })
        .expect("falha ao alocar pty de teste");
    let mut cmd = if cfg!(windows) {
        let mut c = portable_pty::CommandBuilder::new("ping");
        c.args(["-n", "5", "127.0.0.1"]);
        c
    } else {
        let mut c = portable_pty::CommandBuilder::new("sleep");
        c.arg("5");
        c
    };
    cmd.cwd(std::env::temp_dir());
    pty_pair.slave.spawn_command(cmd).expect("falha ao spawnar processo de teste")
}

// ------------------------------------------------------------
// map_sidecar_error_code / detect_known_mc_error / truncate_chars / read_log_tail
// ------------------------------------------------------------

#[test]
fn sidecar_error_known_codes_have_friendly_messages() {
    for code in [
        "config_missing",
        "config_read_failed",
        "config_decode_failed",
        "mesh_auth_failed",
        "no_ip_assigned",
        "listen_mesh_failed",
    ] {
        let (title, message) = map_sidecar_error_code(code, "");
        assert!(!title.is_empty());
        assert!(!message.is_empty());
    }
}

#[test]
fn sidecar_error_listen_local_failed_includes_detail() {
    let (title, message) = map_sidecar_error_code("listen_local_failed", "port 25565 in use");
    assert_eq!(title, "Porta local já em uso");
    assert!(message.contains("port 25565 in use"));
}

#[test]
fn sidecar_error_unknown_code_falls_back_to_detail_or_code() {
    let (_, with_detail) = map_sidecar_error_code("something_new", "raw detail here");
    assert_eq!(with_detail, "raw detail here");

    let (_, without_detail) = map_sidecar_error_code("something_new", "");
    assert!(without_detail.contains("something_new"));
}

#[test]
fn detects_known_minecraft_errors() {
    let cases = [
        ("java.lang.OutOfMemoryError: Java heap space", "out_of_memory"),
        ("Could not reserve enough space for object heap", "out_of_memory"),
        ("UnsupportedClassVersionError: app has been compiled by a more recent version", "java_version_incompatible"),
        ("java.net.BindException: Address already in use", "port_in_use"),
        ("Exception: BindException at ...", "port_in_use"),
        ("You need to agree to the EULA in order to run the server", "eula_not_accepted"),
        ("java.nio.file.AccessDeniedException: C:\\Users\\x\\Documents\\CubicaseServers\\s\\world\\level.dat", "access_denied"),
        ("Failed to save level (Acesso negado)", "access_denied"),
        ("java.io.FileNotFoundException: server.properties (Access is denied)", "access_denied"),
    ];
    for (line, expected_code) in cases {
        let result = detect_known_mc_error(line);
        assert!(result.is_some(), "esperava detectar erro na linha: {line}");
        assert_eq!(result.unwrap().0, expected_code);
    }
}

#[test]
fn detects_known_minecraft_errors_returns_none_for_unrelated_lines() {
    assert!(detect_known_mc_error("[Server thread/INFO]: Done (12.345s)! For help, type \"help\"").is_none());
    assert!(detect_known_mc_error("").is_none());
}

// ------------------------------------------------------------
// is_server_ready_line / decide_mc_shutdown_outcome
//
// Lógica de decisão do ciclo de vida do servidor MC, extraída de
// start_minecraft_server pra ser testável sem spawnar um processo de
// verdade nem depender de AppHandle/State (ver comentário na definição de
// decide_mc_shutdown_outcome em lib.rs).
// ------------------------------------------------------------

#[test]
fn is_server_ready_line_matches_vanilla_and_forge_done_lines() {
    assert!(is_server_ready_line("[12:00:00] [Server thread/INFO]: Done (5.432s)! For help, type \"help\""));
    assert!(is_server_ready_line("[main/INFO] [Server]: Done (32.1s)! For help, type \"help\" or \"?\""));
}

#[test]
fn is_server_ready_line_ignores_lines_without_done_or_without_info() {
    // "Done (" sem "INFO" (ex: alguma outra linha mencionando o texto solto)
    assert!(!is_server_ready_line("Done (isso não é log de verdade)"));
    // "INFO" sem o "Done (" que marca o boot completo
    assert!(!is_server_ready_line("[12:00:00] [Server thread/INFO]: Starting minecraft server version 1.20.1"));
    assert!(!is_server_ready_line(""));
}

#[test]
fn shutdown_outcome_clean_stop_via_stdin_is_normal() {
    // Fluxo feliz: usuário mandou "stop", servidor salvou e saiu com código 0.
    assert_eq!(
        decide_mc_shutdown_outcome(Some(0), true, false),
        McShutdownOutcome::Normal
    );
}

#[test]
fn shutdown_outcome_forced_kill_after_stop_requested_is_still_normal() {
    // stop_minecraft_server_internal força kill se o processo não sair em 15s —
    // mesmo com exit code != 0/desconhecido, foi pedido pelo usuário, não é crash.
    assert_eq!(
        decide_mc_shutdown_outcome(None, true, false),
        McShutdownOutcome::Normal
    );
    assert_eq!(
        decide_mc_shutdown_outcome(Some(1), true, false),
        McShutdownOutcome::Normal
    );
}

#[test]
fn shutdown_outcome_unexpected_exit_without_stop_request_is_crash() {
    // Processo morreu sozinho (exit code != 0) sem ninguém ter pedido "stop".
    assert_eq!(
        decide_mc_shutdown_outcome(Some(1), false, false),
        McShutdownOutcome::Crashed
    );
    // Kill externo (ex: Gerenciador de Tarefas) também não tem exit code limpo.
    assert_eq!(
        decide_mc_shutdown_outcome(None, false, false),
        McShutdownOutcome::Crashed
    );
}

#[test]
fn shutdown_outcome_new_crash_report_always_wins_even_with_clean_exit() {
    // O caso sutil que motivou a estratégia dupla: a JVM as vezes escreve um
    // crash-report e ainda assim sai com código 0 / a parada foi "pedida"
    // (ex: watchdog do próprio Minecraft chamando stop após travar). Um
    // crash-report novo precisa vencer nesses casos, ou o usuário nunca fica
    // sabendo que algo deu errado.
    assert_eq!(
        decide_mc_shutdown_outcome(Some(0), false, true),
        McShutdownOutcome::Crashed
    );
    assert_eq!(
        decide_mc_shutdown_outcome(Some(0), true, true),
        McShutdownOutcome::Crashed
    );
}

#[test]
fn truncate_chars_keeps_short_strings_untouched() {
    assert_eq!(truncate_chars("curto", 100), "curto");
    assert_eq!(truncate_chars("exato", 5), "exato"); // no limite exato, não trunca
}

#[test]
fn truncate_chars_truncates_by_char_count_not_bytes() {
    // "áéíóú" tem 5 chars mas mais de 5 bytes em UTF-8 — truncar por byte quebraria no meio de um caractere.
    let s = "áéíóúçãõ";
    let truncated = truncate_chars(s, 3);
    assert_eq!(truncated, "áéí\n... (truncado)");
}

#[test]
fn read_log_tail_missing_file_returns_none() {
    let tmp = TempDir::new().unwrap();
    assert!(read_log_tail(&server_dir(&tmp), 10).is_none());
}

#[test]
fn read_log_tail_returns_only_last_n_lines() {
    let tmp = TempDir::new().unwrap();
    let logs_dir = tmp.path().join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    let lines: Vec<String> = (1..=20).map(|i| format!("linha {i}")).collect();
    fs::write(logs_dir.join("latest.log"), lines.join("\n")).unwrap();

    let tail = read_log_tail(&server_dir(&tmp), 3).unwrap();
    assert_eq!(tail, "linha 18\nlinha 19\nlinha 20");
}

#[test]
fn read_log_tail_returns_everything_if_fewer_lines_than_requested() {
    let tmp = TempDir::new().unwrap();
    let logs_dir = tmp.path().join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(logs_dir.join("latest.log"), "a\nb").unwrap();

    let tail = read_log_tail(&server_dir(&tmp), 50).unwrap();
    assert_eq!(tail, "a\nb");
}

// ------------------------------------------------------------
// server.properties (read/write) + online-mode + level-name
// ------------------------------------------------------------

#[tokio::test]
async fn read_server_properties_parses_key_value_and_skips_comments() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "# comentário\n\nlevel-name=meu-mundo\nmax-players=10\n");

    let result = read_server_properties(server_dir(&tmp)).await.unwrap();
    assert_eq!(result["level-name"], "meu-mundo");
    assert_eq!(result["max-players"], "10");
}

#[tokio::test]
async fn read_server_properties_missing_file_is_error() {
    let tmp = TempDir::new().unwrap();
    assert!(read_server_properties(server_dir(&tmp)).await.is_err());
}

#[test]
fn max_tick_time_e_desligado_so_quando_ausente() {
    // Ausente (sem newline final): acrescenta -1 sem colar na linha anterior.
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=world");
    ensure_max_tick_time_disabled(&server_dir(&tmp));
    let c = fs::read_to_string(tmp.path().join("server.properties")).unwrap();
    assert_eq!(c, "level-name=world\nmax-tick-time=-1\n");

    // Já definido pelo usuário (inclusive o padrão): respeita.
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "max-tick-time=60000\n");
    ensure_max_tick_time_disabled(&server_dir(&tmp));
    let c = fs::read_to_string(tmp.path().join("server.properties")).unwrap();
    assert_eq!(c, "max-tick-time=60000\n");

    // Sem arquivo: não cria nada.
    let tmp = TempDir::new().unwrap();
    ensure_max_tick_time_disabled(&server_dir(&tmp));
    assert!(!tmp.path().join("server.properties").exists());
}

#[tokio::test]
async fn write_server_properties_updates_existing_key_in_place() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=world\nmax-players=10\n");
    let app_state = AppState::default();

    let mut props = HashMap::new();
    props.insert("max-players".to_string(), "20".to_string());
    write_server_properties(state_from(&app_state), server_dir(&tmp), props).await.unwrap();

    let content = fs::read_to_string(tmp.path().join("server.properties")).unwrap();
    assert!(content.contains("max-players=20"));
    assert!(content.contains("level-name=world"));
    assert!(!content.contains("max-players=10"));
}

#[tokio::test]
async fn write_server_properties_appends_new_key_and_creates_file_if_missing() {
    let tmp = TempDir::new().unwrap();
    let app_state = AppState::default();
    let mut props = HashMap::new();
    props.insert("online-mode".to_string(), "false".to_string());
    write_server_properties(state_from(&app_state), server_dir(&tmp), props).await.unwrap();

    let content = fs::read_to_string(tmp.path().join("server.properties")).unwrap();
    assert!(content.contains("online-mode=false"));
}

#[test]
fn read_online_mode_defaults_to_true_when_missing() {
    let tmp = TempDir::new().unwrap();
    assert!(read_online_mode(&server_dir(&tmp)));
}

#[test]
fn read_online_mode_respects_explicit_false() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "online-mode=false\n");
    assert!(!read_online_mode(&server_dir(&tmp)));
}

#[test]
fn read_online_mode_respects_explicit_true() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "online-mode=true\n");
    assert!(read_online_mode(&server_dir(&tmp)));
}

#[test]
fn read_level_name_defaults_to_world() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(read_level_name(&server_dir(&tmp)), "world");
}

#[test]
fn read_level_name_reads_custom_value() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=meu-mundo\n");
    assert_eq!(read_level_name(&server_dir(&tmp)), "meu-mundo");
}

#[test]
fn read_level_name_falls_back_when_value_is_empty() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=\n");
    assert_eq!(read_level_name(&server_dir(&tmp)), "world");
}

#[test]
fn world_folder_paths_only_returns_existing_dirs() {
    let tmp = TempDir::new().unwrap();
    make_world(&tmp, "world", "");
    make_world(&tmp, "world", "_nether");
    // world_the_end não existe

    let paths = world_folder_paths(&server_dir(&tmp), "world");
    assert_eq!(paths.len(), 2);
}

#[test]
fn world_folder_paths_empty_when_nothing_exists() {
    let tmp = TempDir::new().unwrap();
    assert!(world_folder_paths(&server_dir(&tmp), "world").is_empty());
}

// ------------------------------------------------------------
// world_last_modified
// ------------------------------------------------------------

#[test]
fn world_last_modified_none_when_world_never_existed() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(world_last_modified(server_dir(&tmp)).unwrap(), None);
}

#[test]
fn world_last_modified_some_when_world_has_files() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"fake nbt data").unwrap();

    let result = world_last_modified(server_dir(&tmp)).unwrap();
    assert!(result.is_some());
    // precisa ser um RFC3339 válido, já que autoBackup.ts compara essas strings como opacas.
    assert!(chrono::DateTime::parse_from_rfc3339(&result.unwrap()).is_ok());
}

// ------------------------------------------------------------
// offline_player_uuid / format_uuid_with_dashes
// ------------------------------------------------------------

#[test]
fn offline_player_uuid_matches_minecraft_algorithm() {
    // Valores de referência calculados independentemente (MD5 de
    // "OfflinePlayer:<nome>" com os bits de versão/variante ajustados para
    // UUID v3), não copiados da implementação em Rust.
    assert_eq!(
        offline_player_uuid("TestPlayer123").to_string(),
        "d80b74d8-555e-3ea2-8280-a62da27307e1"
    );
    assert_eq!(
        offline_player_uuid("").to_string(),
        "fc5bc365-aedf-30a8-8b89-04e462e29bde"
    );
}

#[test]
fn offline_player_uuid_is_deterministic_and_unique_per_name() {
    assert_eq!(offline_player_uuid("Steve"), offline_player_uuid("Steve"));
    assert_ne!(offline_player_uuid("Steve"), offline_player_uuid("Alex"));
}

#[test]
fn offline_player_uuid_has_correct_version_and_variant_bits() {
    let uuid = offline_player_uuid("QualquerNome");
    let bytes = uuid.as_bytes();
    assert_eq!(bytes[6] & 0xf0, 0x30, "deveria ser UUID versão 3");
    assert_eq!(bytes[8] & 0xc0, 0x80, "variante deveria ser RFC 4122");
}

#[test]
fn format_uuid_with_dashes_inserts_dashes_correctly() {
    assert_eq!(
        format_uuid_with_dashes("d80b74d8555e3ea28280a62da27307e1"),
        "d80b74d8-555e-3ea2-8280-a62da27307e1"
    );
}

#[test]
fn format_uuid_with_dashes_leaves_wrong_length_untouched() {
    assert_eq!(format_uuid_with_dashes("nao-tem-32-chars"), "nao-tem-32-chars");
    assert_eq!(format_uuid_with_dashes(""), "");
}

#[test]
fn current_ban_timestamp_matches_expected_format() {
    // Formato "YYYY-MM-DD HH:MM:SS +ZZZZ" (o mesmo que banned-players.json do
    // Minecraft usa) — não dá pra comparar o valor exato (depende do agora),
    // então valida a estrutura.
    let ts = current_ban_timestamp();
    let parts: Vec<&str> = ts.split(' ').collect();
    assert_eq!(parts.len(), 3, "esperava 3 partes separadas por espaço: {ts}");
    assert_eq!(parts[0].len(), 10); // YYYY-MM-DD
    assert_eq!(parts[1].len(), 8); // HH:MM:SS
    assert!(parts[2].starts_with('+') || parts[2].starts_with('-'));
}

// ------------------------------------------------------------
// Whitelist / Operadores / Banidos (offline-mode, sem rede)
// ------------------------------------------------------------

fn offline_server(tmp: &TempDir) -> String {
    write_properties(tmp, "online-mode=false\n");
    server_dir(tmp)
}

#[tokio::test]
async fn whitelist_add_list_remove_round_trip() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    assert!(list_whitelist(dir.clone()).await.unwrap().is_empty());

    let added = add_whitelist_player(state_from(&app_state), dir.clone(), "Steve".to_string()).await.unwrap();
    assert_eq!(added.name, "Steve");
    assert_eq!(added.uuid, offline_player_uuid("Steve").to_string());

    let listed = list_whitelist(dir.clone()).await.unwrap();
    assert_eq!(listed.len(), 1);

    remove_whitelist_player(state_from(&app_state), dir.clone(), added.uuid).await.unwrap();
    assert!(list_whitelist(dir.clone()).await.unwrap().is_empty());
}

#[tokio::test]
async fn whitelist_rejects_duplicate_name_case_insensitive() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    add_whitelist_player(state_from(&app_state), dir.clone(), "Steve".to_string()).await.unwrap();
    let err = add_whitelist_player(state_from(&app_state), dir.clone(), "STEVE".to_string()).await;
    assert!(err.is_err());
}

#[tokio::test]
async fn whitelist_remove_nonexistent_is_error() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();
    let err = remove_whitelist_player(state_from(&app_state), dir, "uuid-que-nao-existe".to_string()).await;
    assert!(err.is_err());
}

#[tokio::test]
async fn ops_add_grants_level_four_by_default() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    let op = add_op(state_from(&app_state), dir.clone(), "Alex".to_string()).await.unwrap();
    assert_eq!(op.level, 4);
    assert!(!op.bypasses_player_limit);

    remove_op(state_from(&app_state), dir.clone(), op.uuid).await.unwrap();
    assert!(list_ops(dir).await.unwrap().is_empty());
}

#[tokio::test]
async fn ban_player_uses_default_reason_when_none_given() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    let banned = ban_player(state_from(&app_state), dir.clone(), "Grief3r".to_string(), None).await.unwrap();
    assert_eq!(banned.reason, "Banido por um operador.");
    assert_eq!(banned.expires, "forever");

    let err = ban_player(state_from(&app_state), dir.clone(), "Grief3r".to_string(), None).await;
    assert!(err.is_err(), "não deveria permitir banir o mesmo jogador duas vezes");

    pardon_player(state_from(&app_state), dir.clone(), banned.uuid).await.unwrap();
    assert!(list_banned_players(dir).await.unwrap().is_empty());
}

#[tokio::test]
async fn ban_player_keeps_custom_reason() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    let banned = ban_player(state_from(&app_state), dir, "Grief3r".to_string(), Some("Xingou no chat".to_string())).await.unwrap();
    assert_eq!(banned.reason, "Xingou no chat");
}

#[tokio::test]
async fn ban_ip_round_trip_and_duplicate_rejection() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();

    ban_ip(state_from(&app_state), dir.clone(), "203.0.113.9".to_string(), None).await.unwrap();
    let err = ban_ip(state_from(&app_state), dir.clone(), "203.0.113.9".to_string(), None).await;
    assert!(err.is_err());

    pardon_ip(state_from(&app_state), dir.clone(), "203.0.113.9".to_string()).await.unwrap();
    assert!(list_banned_ips(dir).await.unwrap().is_empty());
}

#[tokio::test]
async fn pardon_ip_nonexistent_is_error() {
    let tmp = TempDir::new().unwrap();
    let dir = offline_server(&tmp);
    let app_state = AppState::default();
    assert!(pardon_ip(state_from(&app_state), dir, "203.0.113.9".to_string()).await.is_err());
}

// ------------------------------------------------------------
// read_json_list / write_json_list (usados por whitelist/ops/bans)
// ------------------------------------------------------------

#[test]
fn read_json_list_missing_file_returns_empty() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("nao-existe.json");
    let result: Vec<WhitelistEntry> = read_json_list(&path).unwrap();
    assert!(result.is_empty());
}

#[test]
fn read_json_list_empty_file_returns_empty() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("vazio.json");
    fs::write(&path, "").unwrap();
    let result: Vec<WhitelistEntry> = read_json_list(&path).unwrap();
    assert!(result.is_empty());
}

#[test]
fn read_json_list_malformed_json_is_error() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("corrompido.json");
    fs::write(&path, "{ isso nao eh um array valido").unwrap();
    let result: Result<Vec<WhitelistEntry>, String> = read_json_list(&path);
    assert!(result.is_err());
}

// ------------------------------------------------------------
// Backup / restauração / reset de mundo
// ------------------------------------------------------------

#[tokio::test]
async fn backup_world_fails_when_no_world_exists() {
    let tmp = TempDir::new().unwrap();
    let err = backup_world(server_dir(&tmp), backups_dir_for(&tmp)).await;
    assert!(err.is_err());
}

#[tokio::test]
async fn backup_world_creates_zip_with_world_contents() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"conteudo de teste").unwrap();
    let backups_dir = backups_dir_for(&tmp);

    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();
    assert!(info.file_name.starts_with("world_"));
    assert!(info.file_name.ends_with(".zip"));
    assert!(info.size_bytes > 0);

    let backups = list_world_backups(server_dir(&tmp), backups_dir).await.unwrap();
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].file_name, info.file_name);
}

#[tokio::test]
async fn list_world_backups_empty_when_no_backups_dir() {
    let tmp = TempDir::new().unwrap();
    assert!(list_world_backups(server_dir(&tmp), backups_dir_for(&tmp)).await.unwrap().is_empty());
}

#[tokio::test]
async fn restore_world_backup_round_trip_replaces_world_contents() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"versao original").unwrap();
    let app_state = AppState::default();
    let backups_dir = backups_dir_for(&tmp);

    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();

    // Simula progresso do jogo depois do backup.
    fs::write(world.join("level.dat"), b"versao mais nova, sera perdida").unwrap();
    fs::write(world.join("novo-arquivo.txt"), b"nao existia no backup").unwrap();

    restore_world_backup(state_from(&app_state), server_dir(&tmp), backups_dir, info.file_name).await.unwrap();

    let restored = fs::read(world.join("level.dat")).unwrap();
    assert_eq!(restored, b"versao original");
}

#[tokio::test]
async fn restore_world_backup_missing_file_is_error() {
    let tmp = TempDir::new().unwrap();
    make_world(&tmp, "world", "");
    let app_state = AppState::default();
    let err = restore_world_backup(state_from(&app_state), server_dir(&tmp), backups_dir_for(&tmp), "nao-existe.zip".to_string()).await;
    assert!(err.is_err());
}

#[tokio::test]
async fn restore_world_backup_rejects_corrupted_zip_and_preserves_world() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"mundo original intacto").unwrap();
    let app_state = AppState::default();

    let backups_dir = backups_dir_for(&tmp);
    fs::create_dir_all(&backups_dir).unwrap();
    fs::write(std::path::Path::new(&backups_dir).join("corrompido.zip"), b"isso nao eh um zip de verdade").unwrap();

    let err = restore_world_backup(state_from(&app_state), server_dir(&tmp), backups_dir, "corrompido.zip".to_string()).await;
    assert!(err.is_err());

    // O mundo original não pode ter sido tocado por um backup corrompido.
    let content = fs::read(world.join("level.dat")).unwrap();
    assert_eq!(content, b"mundo original intacto");
}

#[tokio::test]
async fn delete_world_backup_missing_is_error_existing_is_removed() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"x").unwrap();
    let backups_dir = backups_dir_for(&tmp);
    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();

    assert!(delete_world_backup(backups_dir.clone(), "nao-existe.zip".to_string()).await.is_err());

    delete_world_backup(backups_dir.clone(), info.file_name).await.unwrap();
    assert!(list_world_backups(server_dir(&tmp), backups_dir).await.unwrap().is_empty());
}

#[tokio::test]
async fn list_world_backups_migrates_legacy_backups_from_server_dir() {
    // Regressão: quem já tinha backups em `{server_dir}/backups` (localização
    // antiga, antes de backups passarem a viver fora da pasta do servidor)
    // não pode perder acesso a eles — devem aparecer migrados pra
    // `backups_dir` na primeira listagem.
    let tmp = TempDir::new().unwrap();
    let legacy_dir = tmp.path().join("backups");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(legacy_dir.join("world_legado.zip"), b"conteudo antigo").unwrap();

    let backups_dir = backups_dir_for(&tmp);
    let backups = list_world_backups(server_dir(&tmp), backups_dir.clone()).await.unwrap();

    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].file_name, "world_legado.zip");
    assert!(std::path::Path::new(&backups_dir).join("world_legado.zip").is_file());
    // A pasta antiga não deve mais ter o arquivo (foi movido, não copiado).
    assert!(!legacy_dir.join("world_legado.zip").exists());
}

#[tokio::test]
async fn list_world_backups_migration_never_overwrites_existing_file_in_new_location() {
    let tmp = TempDir::new().unwrap();
    let legacy_dir = tmp.path().join("backups");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(legacy_dir.join("world_x.zip"), b"versao antiga (legado)").unwrap();

    let backups_dir = backups_dir_for(&tmp);
    fs::create_dir_all(&backups_dir).unwrap();
    fs::write(std::path::Path::new(&backups_dir).join("world_x.zip"), b"versao nova (ja migrada)").unwrap();

    list_world_backups(server_dir(&tmp), backups_dir.clone()).await.unwrap();

    let content = fs::read(std::path::Path::new(&backups_dir).join("world_x.zip")).unwrap();
    assert_eq!(content, b"versao nova (ja migrada)");
}

#[tokio::test]
async fn reset_world_removes_folders_and_errors_when_nothing_to_reset() {
    let tmp = TempDir::new().unwrap();
    let app_state = AppState::default();
    assert!(reset_world(state_from(&app_state), server_dir(&tmp), backups_dir_for(&tmp)).await.is_err());

    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"mundo de antes do reset").unwrap();
    let backup = reset_world(state_from(&app_state), server_dir(&tmp), backups_dir_for(&tmp)).await.unwrap();
    assert!(!world.exists());

    // O mundo antigo ficou salvo, com o nome deixando claro que é o backup de antes do reset.
    assert!(
        backup.file_name.starts_with(PRE_RESET_PREFIX_PT) || backup.file_name.starts_with(PRE_RESET_PREFIX_EN),
        "{}", backup.file_name
    );
    assert_eq!(backup.kind, "pre_reset");
    let zip_path = std::path::Path::new(&backups_dir_for(&tmp)).join(&backup.file_name);
    let mut zip = zip::ZipArchive::new(fs::File::open(zip_path).unwrap()).unwrap();
    let mut content = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("world/level.dat").unwrap(), &mut content).unwrap();
    assert_eq!(content, "mundo de antes do reset");

    // E aparece na lista de backups como "pre_reset" (a retenção automática não conta como backup comum).
    let listed = list_world_backups(server_dir(&tmp), backups_dir_for(&tmp)).await.unwrap();
    assert_eq!(listed.iter().filter(|b| b.kind == "pre_reset").count(), 1);
}

#[tokio::test]
async fn reset_world_nao_apaga_o_mundo_se_o_backup_de_seguranca_falhar() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"precisa continuar aqui").unwrap();
    // "pasta" de backups que na verdade é um arquivo: criar o backup falha.
    let not_a_dir = tmp.path().join("arquivo-no-lugar-da-pasta");
    fs::write(&not_a_dir, b"x").unwrap();
    let app_state = AppState::default();
    let result = reset_world(state_from(&app_state), server_dir(&tmp), not_a_dir.to_string_lossy().to_string()).await;
    assert!(result.is_err());
    assert!(world.join("level.dat").exists(), "sem backup, sem reset");
}

#[test]
fn backup_normal_e_de_seguranca_sao_distinguidos_pelo_nome() {
    assert_eq!(backup_kind("world_20261024-101500.zip"), "manual");
    assert_eq!(backup_kind("ANTES-DO-RESET_world_20261024-101500.zip"), "pre_reset");
    assert_eq!(backup_kind("BEFORE-RESET_world_20261024-101500.zip"), "pre_reset");
    assert_eq!(backup_kind("ANTES-DE-RESTAURAR_world_20261024-101500.zip"), "pre_restore");
    assert_eq!(backup_kind("BEFORE-RESTORE_world_20261024-101500.zip"), "pre_restore");
}

// ------------------------------------------------------------
// ensure_mc_server_stopped
//
// Regressão do achado de pré-lançamento: nada no backend impedia
// reset_world/restore_world_backup/whitelist-ops-bans/mods de rodar com o
// processo Java ainda vivo (só a UI evitava isso, e só em alguns painéis —
// o de Jogadores checava apenas `serverStatus === "online"`, deixando os
// estados "starting"/"stopping" passarem direto pra edição de arquivo).
// ------------------------------------------------------------

#[test]
fn ensure_mc_server_stopped_allows_when_no_process_is_set() {
    let app_state = AppState::default();
    assert!(ensure_mc_server_stopped(&app_state).is_ok());
}

#[test]
fn ensure_mc_server_stopped_rejects_when_process_is_alive() {
    let app_state = AppState::default();
    *app_state.minecraft_process.lock().unwrap() = Some(spawn_fake_running_process());

    assert!(ensure_mc_server_stopped(&app_state).is_err());

    // Limpa o processo de teste antes de sair — não deixa órfão rodando.
    let taken = app_state.minecraft_process.lock().unwrap().take();
    if let Some(mut child) = taken {
        let _ = child.kill();
    }
}

#[tokio::test]
async fn reset_world_rejects_and_leaves_world_untouched_while_process_alive() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"nao pode sumir").unwrap();

    let app_state = AppState::default();
    *app_state.minecraft_process.lock().unwrap() = Some(spawn_fake_running_process());

    let result = reset_world(state_from(&app_state), server_dir(&tmp), backups_dir_for(&tmp)).await;
    assert!(result.is_err(), "reset_world não deveria rodar com o processo vivo");
    assert!(world.join("level.dat").exists(), "mundo não pode ter sido tocado");

    let taken = app_state.minecraft_process.lock().unwrap().take();
    if let Some(mut child) = taken {
        let _ = child.kill();
    }
}

// ------------------------------------------------------------
// Mods (listar / habilitar-desabilitar / apagar)
// ------------------------------------------------------------

#[tokio::test]
async fn list_mods_filters_and_sorts_correctly() {
    let tmp = TempDir::new().unwrap();
    let mods_dir = tmp.path().join("mods");
    fs::create_dir_all(&mods_dir).unwrap();
    fs::write(mods_dir.join("Zebra.jar"), b"x").unwrap();
    fs::write(mods_dir.join("apple.jar.disabled"), b"x").unwrap();
    fs::write(mods_dir.join("nota-mod.txt"), b"x").unwrap(); // deve ser ignorado

    let mods = list_mods(server_dir(&tmp), None).await.unwrap();
    assert_eq!(mods.len(), 2);
    // ordenação case-insensitive: "apple" antes de "Zebra"
    assert_eq!(mods[0].display_name, "apple.jar");
    assert!(!mods[0].enabled);
    assert_eq!(mods[1].display_name, "Zebra.jar");
    assert!(mods[1].enabled);
}

#[tokio::test]
async fn list_mods_empty_when_folder_missing() {
    let tmp = TempDir::new().unwrap();
    assert!(list_mods(server_dir(&tmp), None).await.unwrap().is_empty());
}

#[tokio::test]
async fn toggle_mod_disables_and_reenables() {
    let tmp = TempDir::new().unwrap();
    let mods_dir = tmp.path().join("mods");
    fs::create_dir_all(&mods_dir).unwrap();
    fs::write(mods_dir.join("Test.jar"), b"x").unwrap();
    let app_state = AppState::default();

    toggle_mod(state_from(&app_state), server_dir(&tmp), "Test.jar".to_string(), None).await.unwrap();
    assert!(mods_dir.join("Test.jar.disabled").exists());
    assert!(!mods_dir.join("Test.jar").exists());

    toggle_mod(state_from(&app_state), server_dir(&tmp), "Test.jar.disabled".to_string(), None).await.unwrap();
    assert!(mods_dir.join("Test.jar").exists());
}

#[tokio::test]
async fn toggle_mod_missing_file_is_error() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("mods")).unwrap();
    let app_state = AppState::default();
    assert!(toggle_mod(state_from(&app_state), server_dir(&tmp), "fantasma.jar".to_string(), None).await.is_err());
}

#[tokio::test]
async fn delete_mod_removes_file_missing_is_error() {
    let tmp = TempDir::new().unwrap();
    let mods_dir = tmp.path().join("mods");
    fs::create_dir_all(&mods_dir).unwrap();
    fs::write(mods_dir.join("Test.jar"), b"x").unwrap();
    let app_state = AppState::default();

    assert!(delete_mod(state_from(&app_state), server_dir(&tmp), "fantasma.jar".to_string(), None).await.is_err());

    delete_mod(state_from(&app_state), server_dir(&tmp), "Test.jar".to_string(), None).await.unwrap();
    assert!(!mods_dir.join("Test.jar").exists());
}

// ------------------------------------------------------------
// Recorte/redimensionamento de ícone
// ------------------------------------------------------------

#[test]
fn crop_and_resize_icon_always_outputs_64x64_square() {
    // Imagem larga (100x50) — deve recortar o excesso e não distorcer.
    let wide = image::DynamicImage::ImageRgba8(image::RgbaImage::new(100, 50));
    let result = crop_and_resize_icon(wide);
    assert_eq!((result.width(), result.height()), (64, 64));

    // Imagem alta (50x100).
    let tall = image::DynamicImage::ImageRgba8(image::RgbaImage::new(50, 100));
    let result = crop_and_resize_icon(tall);
    assert_eq!((result.width(), result.height()), (64, 64));

    // Já quadrada, mas em tamanho diferente de 64.
    let square = image::DynamicImage::ImageRgba8(image::RgbaImage::new(200, 200));
    let result = crop_and_resize_icon(square);
    assert_eq!((result.width(), result.height()), (64, 64));
}

// ------------------------------------------------------------
// ConnectionSessionResponse — desserialização da resposta da API Central
// ------------------------------------------------------------
// A API (api/src/index.ts, handleCreateConnectionSession) devolve o payload
// em camelCase. Já aconteceu do struct ficar sem `rename_all` e todo
// `start_network_node` falhar com "missing field `session_id`" — trava a
// UI logo depois de "Autenticando sessão de rede". Este teste existe pra
// pegar essa regressão no `cargo test` em vez de só na hora de testar a UI.

#[test]
fn connection_session_response_parses_camel_case_payload() {
    let payload = serde_json::json!({
        "sessionId": "sess_abc123",
        "launcher": "link-v1",
        "launcherVersion": 1,
        "protocolVersion": 1,
        "credentials": { "signalUrl": "wss://x/ws", "signalToken": "t", "peerId": "sess_abc123" },
        "leaseDurationMs": 60000,
        "expiresAt": "2026-09-09T00:00:00Z",
    });

    let parsed: crate::api_client::ConnectionSessionResponse =
        serde_json::from_value(payload).expect("deve desserializar o payload camelCase da API");

    assert_eq!(parsed.session_id, "sess_abc123");
    assert_eq!(parsed.launcher_version, 1);
    assert_eq!(parsed.protocol_version, 1);
    assert_eq!(parsed.lease_duration_ms, 60000);
    assert_eq!(parsed.expires_at, "2026-09-09T00:00:00Z");
}

// ------------------------------------------------------------
// is_safe_relative_component / read_level_name
//
// Regressão do achado de pré-lançamento: um `level-name` malicioso ou mal
// editado em server.properties (valor absoluto ou com "..") não pode
// escapar do diretório do servidor ao ser usado por
// reset_world/backup_world/restore_world_backup — sem essa validação, um
// clique em "Resetar Mundo" podia apagar recursivamente qualquer pasta da
// máquina do usuário.
// ------------------------------------------------------------

#[test]
fn is_safe_relative_component_accepts_normal_single_component_names() {
    assert!(is_safe_relative_component("world"));
    assert!(is_safe_relative_component("my_world-2"));
    assert!(is_safe_relative_component("MUNDO_ACENTUADO_é"));
}

#[test]
fn is_safe_relative_component_rejects_traversal_and_absolute_paths() {
    assert!(!is_safe_relative_component(""));
    assert!(!is_safe_relative_component("."));
    assert!(!is_safe_relative_component(".."));
    assert!(!is_safe_relative_component("../../../Users/Someone/Desktop"));
    assert!(!is_safe_relative_component("C:\\Users\\Someone\\Documents"));
    assert!(!is_safe_relative_component("/etc/passwd"));
    assert!(!is_safe_relative_component("world/../../escape"));
    // Mais de um componente (mesmo sem ".."): também rejeitado, world_folder_paths
    // só espera um nome de pasta simples, não um caminho com subpastas.
    assert!(!is_safe_relative_component("sub/world"));
}

#[test]
fn read_level_name_falls_back_to_world_on_absolute_or_traversal_value() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=C:\\Users\\Someone\\Documents\n");
    assert_eq!(read_level_name(&server_dir(&tmp)), "world");

    let tmp2 = TempDir::new().unwrap();
    write_properties(&tmp2, "level-name=../../../Desktop\n");
    assert_eq!(read_level_name(&server_dir(&tmp2)), "world");
}

// ------------------------------------------------------------
// atomic_write
//
// Regressão do achado de pré-lançamento: write_server_properties/
// write_json_list (whitelist/ops/bans) usavam std::fs::write direto, que
// TRUNCA o arquivo antes de escrever — um crash/disco cheio no meio podia
// zerar a whitelist inteira. atomic_write escreve num arquivo temporário e
// só troca por rename, que é atômico no mesmo diretório.
// ------------------------------------------------------------

#[test]
fn atomic_write_creates_file_with_expected_content_and_no_leftover_tmp() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("whitelist.json");
    atomic_write(&path, b"[]").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[]");

    let entries: Vec<_> = fs::read_dir(tmp.path()).unwrap().filter_map(|e| e.ok()).collect();
    assert_eq!(entries.len(), 1, "esperava só o arquivo final, sem .tmp-* sobrando");
}

#[test]
fn atomic_write_fully_replaces_previous_content() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("server.properties");
    fs::write(&path, "level-name=world\nmax-players=20\n").unwrap();
    atomic_write(&path, b"level-name=world\nmax-players=5\n").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "level-name=world\nmax-players=5\n");
}

// ------------------------------------------------------------
// restore_world_backup
//
// Regressão do achado de pré-lançamento: o rollback ao falhar a extração
// ignorava erros (`let _ =`) e apagava a pasta de staging incondicionalmente
// — podendo perder o backup que falhou E o mundo original numa única
// operação. Os testes abaixo cobrem os dois caminhos que NÃO mudaram de
// comportamento (sucesso normal e zip corrompido detectado antes de tocar
// no mundo) — o caminho de falha-no-meio-do-rollback em si depende de um
// erro de I/O real (arquivo travado) e não é reproduzido de forma
// determinística aqui; ver scripts/mc-lifecycle-checklist.md.
// ------------------------------------------------------------

#[tokio::test]
async fn restore_world_backup_roundtrip_restores_original_content() {
    let tmp = TempDir::new().unwrap();
    let dir = server_dir(&tmp);
    write_properties(&tmp, "level-name=world\n");
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("marker.txt"), "original").unwrap();
    let app_state = AppState::default();
    let backups_dir = backups_dir_for(&tmp);

    let backup = backup_world(dir.clone(), backups_dir.clone()).await.expect("backup deve funcionar");

    // Simula o mundo "avançando" depois do backup.
    fs::write(world.join("marker.txt"), "changed after backup").unwrap();

    restore_world_backup(state_from(&app_state), dir.clone(), backups_dir, backup.file_name)
        .await
        .expect("restore deve funcionar");

    assert_eq!(fs::read_to_string(world.join("marker.txt")).unwrap(), "original");

    let leftover_staging = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with(".restore_staging_"));
    assert!(!leftover_staging, "staging_dir deveria ter sido limpo após sucesso");
}

#[tokio::test]
async fn restore_world_backup_corrupted_zip_leaves_original_world_untouched() {
    let tmp = TempDir::new().unwrap();
    let dir = server_dir(&tmp);
    write_properties(&tmp, "level-name=world\n");
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("marker.txt"), "original").unwrap();

    let backups_dir = backups_dir_for(&tmp);
    fs::create_dir_all(&backups_dir).unwrap();
    fs::write(std::path::Path::new(&backups_dir).join("bad.zip"), b"not a real zip file").unwrap();
    let app_state = AppState::default();

    let result = restore_world_backup(state_from(&app_state), dir.clone(), backups_dir, "bad.zip".to_string()).await;
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(world.join("marker.txt")).unwrap(), "original");
}

// ------------------------------------------------------------
// Conflito de papel da rede (host × guest)
// ------------------------------------------------------------

#[test]
fn role_conflict_only_when_active_role_differs() {
    assert!(!network_role_conflict(None, "host"));
    assert!(!network_role_conflict(None, "guest"));
    assert!(!network_role_conflict(Some("host"), "host"));
    assert!(!network_role_conflict(Some("guest"), "guest"));
    assert!(network_role_conflict(Some("host"), "guest"));
    assert!(network_role_conflict(Some("guest"), "host"));
}

// ------------------------------------------------------------
// Painel remoto: não reenviar o que não mudou
// ------------------------------------------------------------

#[test]
fn panel_agent_ignora_apenas_o_carimbo_ts_ao_comparar_mensagens() {
    use crate::panel_agent::same_ignoring_ts;
    let a = r#"{"type":"status","serverRunning":false,"playerCount":0,"ts":"2026-01-01T00:00:00Z"}"#;
    let b = r#"{"type":"status","serverRunning":false,"playerCount":0,"ts":"2026-01-01T00:00:05Z"}"#;
    assert!(same_ignoring_ts(a, b));

    let mudou = r#"{"type":"status","serverRunning":true,"playerCount":0,"ts":"2026-01-01T00:00:05Z"}"#;
    assert!(!same_ignoring_ts(a, mudou));

    // Sem JSON válido nunca é "igual": na dúvida, envia.
    assert!(!same_ignoring_ts("lixo", "lixo"));
}

// ------------------------------------------------------------
// download_mod_file: origem e destino (lista de mods vem de terceiros)
// ------------------------------------------------------------

#[test]
fn mod_download_aceita_so_cdn_do_modrinth_e_proxy_local() {
    let ok = |u: &str| validate_mod_download(u, "C:/mods/a.jar").is_ok();
    assert!(ok("https://cdn.modrinth.com/data/x/versions/y/a.jar"));
    assert!(ok("http://127.0.0.1:25568/mods/file?code=ABC&name=a.jar"));
    assert!(!ok("http://cdn.modrinth.com/a.jar"), "sem TLS");
    assert!(!ok("https://evil.example/a.jar"));
    assert!(!ok("https://cdn.modrinth.com.evil.example/a.jar"));
    assert!(!ok("https://cdn.modrinth.com:8443/a.jar"));
    assert!(!ok("http://127.0.0.1:9999/a.jar"), "outra porta local");
    assert!(!ok("http://localhost:25568/a.jar"));
    assert!(!ok("file:///C:/Windows/win.ini"));
}

#[test]
fn mod_download_so_escreve_jar_sem_parent_dir() {
    let url = "https://cdn.modrinth.com/a.jar";
    assert!(validate_mod_download(url, "C:/srv/mods/ok.JAR").is_ok());
    assert!(validate_mod_download(url, "C:/srv/mods/../../Startup/x.jar").is_err());
    assert!(validate_mod_download(url, "C:/srv/mods/x.bat").is_err());
    assert!(validate_mod_download(url, "C:/srv/mods/x.jar.bat").is_err());
}

// ------------------------------------------------------------
// backup_world: session.lock fora do zip, escrita via .tmp, sem parciais
// ------------------------------------------------------------

#[tokio::test]
async fn backup_world_skips_session_lock_and_leaves_no_temp_files() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"dados").unwrap();
    fs::write(world.join("session.lock"), b"travado pelo Java").unwrap();
    let backups_dir = backups_dir_for(&tmp);
    fs::create_dir_all(&backups_dir).unwrap();
    // resto de uma tentativa interrompida
    fs::write(PathBuf::from(&backups_dir).join("world_antigo.zip.tmp"), b"parcial").unwrap();

    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();

    let zip_path = PathBuf::from(&backups_dir).join(&info.file_name);
    let mut archive = zip::ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
    let names: Vec<String> = (0..archive.len()).map(|i| archive.by_index(i).unwrap().name().unwrap().to_string()).collect();
    assert!(names.iter().any(|n| n.ends_with("level.dat")), "level.dat precisa estar no backup: {:?}", names);
    assert!(!names.iter().any(|n| n.ends_with("session.lock")), "session.lock nao pode entrar: {:?}", names);

    let leftovers: Vec<String> = fs::read_dir(&backups_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "nenhum .tmp pode sobrar: {:?}", leftovers);
    assert_eq!(list_world_backups(server_dir(&tmp), backups_dir).await.unwrap().len(), 1);
}

#[test]
fn backup_excluded_files_are_only_lock_and_temp() {
    assert!(is_backup_excluded_file("world/session.lock"));
    assert!(is_backup_excluded_file("world/SESSION.LOCK"));
    assert!(is_backup_excluded_file("world/data/x.tmp"));
    assert!(!is_backup_excluded_file("world/level.dat"));
    assert!(!is_backup_excluded_file("world/region/r.0.0.mca"));
}

// ------------------------------------------------------------
// servidor HTTP local: percent_decode nao pode dar panic (nem aceitar lixo)
// ------------------------------------------------------------

#[test]
fn percent_decode_handles_multibyte_and_invalid_sequences_without_panic() {
    assert_eq!(percent_decode("JEI%20%5B1.20.1%5D.jar"), "JEI [1.20.1].jar");
    assert_eq!(percent_decode("a+b"), "a b");
    // "%" seguido de caractere multibyte: antes fatiava o &str no meio do caractere (panic)
    assert_eq!(percent_decode("%aé"), "%aé");
    assert_eq!(percent_decode("%é1"), "%é1");
    assert_eq!(percent_decode("100%"), "100%");
    assert_eq!(percent_decode("%zz"), "%zz");
    assert_eq!(percent_decode("%c3%a9"), "é");
}

#[test]
fn linhas_do_log_tem_data_e_hora_legiveis_e_cada_execucao_comeca_com_separador() {
    use chrono::TimeZone;
    let t = chrono::Local.with_ymd_and_hms(2026, 10, 8, 19, 11, 30).unwrap();
    assert_eq!(format_log_line(t, "Servidor online"), "[2026-10-08 19:11:30] Servidor online\n");
    let banner = session_banner(t, "0.6.0");
    assert!(banner.contains("Cubicase 0.6.0 iniciado em 2026-10-08 19:11:30"));
    assert!(banner.starts_with('\n') && banner.ends_with('\n'), "linha em branco antes, para destacar a sessão");
}

#[test]
fn token_expirado_do_sidecar_vira_aviso_amigavel_e_nao_erro_generico() {
    let (title, message) = map_sidecar_error_code("token_expired", "a sala recusou o token");
    assert_eq!(title, tr!("sidecar.tokenExpired.title"));
    assert!(message.contains("reconectando"), "a mensagem deve dizer que o app se recupera sozinho: {message}");
}

#[test]
fn origem_de_mods_aceita_o_servidor_de_mods_do_host_so_na_rede_do_radmin() {
    let ok = |u: &str| is_allowed_mod_origin(&reqwest::Url::parse(u).unwrap());
    // os dois caminhos legítimos que já existiam
    assert!(ok("https://cdn.modrinth.com/data/x/versions/y/mod.jar"));
    assert!(ok("http://127.0.0.1:25568/mods/file?code=ABC&name=a.jar"));
    // plano B: o servidor de mods do host, no IP do Radmin e na porta do registro
    assert!(ok("http://26.202.7.93:25567/mods/file?code=ABC&name=a.jar"));
    // nada além disso
    assert!(!ok("http://26.202.7.93:25568/mods/file"), "porta errada");
    assert!(!ok("http://26.202.7.93:22/mods/file"), "porta errada");
    assert!(!ok("http://192.168.1.5:25567/mods/file"), "IP de rede local qualquer");
    assert!(!ok("http://100.64.0.1:25567/mods/file"), "fora da faixa do Radmin");
    assert!(!ok("http://127.0.0.1:25567/mods/file"), "o registro local não é origem de download");
    assert!(!ok("https://26.202.7.93:25567/mods/file"), "só http na rede do Radmin");
    assert!(!ok("http://evil.example:25567/mods/file"));
}


#[test]
fn lista_de_mods_do_radmin_so_monta_url_para_ip_do_radmin_e_codigo_simples() {
    let ok = radmin_mods_url("26.202.7.93", "ABC123").unwrap();
    assert_eq!(ok.as_str(), "http://26.202.7.93:25567/mods?code=ABC123");
    for host in ["127.0.0.1", "192.168.1.5", "evil.example", "26.202.7.93:80", "26.1.1", "", "26.202.7.93/../x"] {
        assert_eq!(radmin_mods_url(host, "ABC123").unwrap_err(), "INVALID_HOST", "{host}");
    }
    for code in ["", "AB C", "ABC&x=1", "../../etc", "A".repeat(17).as_str(), "ÁBC"] {
        assert_eq!(radmin_mods_url("26.1.2.3", code).unwrap_err(), "INVALID_CODE", "{code}");
    }
}

// ------------------------------------------------------------
// Validação dos comandos que recebem caminho/URL do frontend
// (segunda linha de defesa: um XSS ou um pacote forjado não pode virar
// download de qualquer lugar, nem apagar/abrir pastas arbitrárias).
// ------------------------------------------------------------

#[test]
fn download_so_aceita_https_de_origens_conhecidas() {
    let ok = |u: &str| is_allowed_download_origin(&reqwest::Url::parse(u).unwrap());
    for u in [
        "https://piston-data.mojang.com/v1/objects/x/server.jar",
        "https://fill-data.papermc.io/v1/objects/x/paper.jar",
        "https://maven.minecraftforge.net/net/minecraftforge/forge/1/forge-installer.jar",
        "https://github.com/adoptium/temurin21-binaries/releases/download/x/y.zip",
        "https://objects.githubusercontent.com/x",
        "https://cdn.modrinth.com/data/a/versions/b/m.jar",
        "https://edge.forgecdn.net/files/1/2/m.jar",
    ] {
        assert!(ok(u), "{u}");
    }
    for u in [
        "http://piston-data.mojang.com/x.jar",          // sem TLS
        "https://evil.example/x.jar",
        "https://mojang.com.evil.example/x.jar",         // sufixo falso
        "https://notmojang.com/x.jar",
        "https://cdn.modrinth.com:8443/x.jar",           // porta fora do padrão
        "http://127.0.0.1:25568/mods/file",
        "file:///C:/Windows/System32/x",
    ] {
        assert!(!ok(u), "{u}");
    }
}

#[test]
fn destino_de_download_precisa_ser_absoluto_e_sem_pontos_pontos() {
    let url = "https://cdn.modrinth.com/data/a/m.jar";
    assert!(validate_download_request(url, r"C:\Users\ana\Documents\CubicaseServers\s\mods\m.jar").is_ok());
    for bad in ["m.jar", r"..\m.jar", r"C:\Users\ana\..\..\Windows\m.jar"] {
        assert!(validate_download_request(url, bad).is_err(), "{bad}");
    }
    assert!(validate_download_request("https://evil.example/m.jar", r"C:\x\m.jar").is_err());
}

#[test]
fn extracao_da_jre_so_apaga_pastas_dentro_de_runtime() {
    assert!(is_jre_extract_target(std::path::Path::new(r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime\java-21")));
    for bad in [
        r"C:\Users\ana\Documents",
        r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime",
        r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime\..\..\Documents",
        r"runtime\java-21",
        r"C:\",
    ] {
        assert!(!is_jre_extract_target(std::path::Path::new(bad)), "{bad}");
    }
}

#[test]
fn so_pasta_de_servidor_de_verdade_pode_ser_liberada_ao_frontend() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    // só marcadores de nome não bastam
    fs::write(dir.join("server.properties"), "server-port=25565
motd=x
").unwrap();
    fs::write(dir.join("eula.txt"), "eula=true
").unwrap();
    assert!(!is_server_dir_candidate(&dir), "sem nada para iniciar");
    // user_jvm_args + args file: Forge moderno
    fs::write(dir.join("user_jvm_args.txt"), "-Xmx2G
").unwrap();
    let d = dir.join("libraries/net/minecraftforge/forge/1.20.1-47.2.0");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("win_args.txt"), "x").unwrap();
    assert!(is_server_dir_candidate(&dir));
    assert!(!is_server_dir_candidate(&dir.join("..").join(dir.file_name().unwrap())), "com ..");
    assert!(!is_server_dir_candidate(std::path::Path::new("server")), "relativo");
}

#[tokio::test]
async fn restaurar_salva_antes_o_mundo_atual_num_backup_de_seguranca() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"versao original").unwrap();
    let app_state = AppState::default();
    let backups_dir = backups_dir_for(&tmp);
    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();
    assert_eq!(info.kind, "manual");

    fs::write(world.join("level.dat"), b"progresso que a restauracao ia perder").unwrap();
    let safety = restore_world_backup(state_from(&app_state), server_dir(&tmp), backups_dir.clone(), info.file_name)
        .await
        .unwrap()
        .expect("havia um mundo atual: deve existir a cópia de segurança");

    assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"versao original");
    assert_eq!(safety.kind, "pre_restore");
    assert!(
        safety.file_name.starts_with(PRE_RESTORE_PREFIX_PT) || safety.file_name.starts_with(PRE_RESTORE_PREFIX_EN),
        "{}", safety.file_name
    );
    // O progresso "perdido" está dentro da cópia de segurança.
    let zip_path = std::path::Path::new(&backups_dir).join(&safety.file_name);
    let mut zip = zip::ZipArchive::new(fs::File::open(zip_path).unwrap()).unwrap();
    let mut content = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("world/level.dat").unwrap(), &mut content).unwrap();
    assert_eq!(content, "progresso que a restauracao ia perder");
}

#[tokio::test]
async fn restaurar_sem_mundo_atual_nao_precisa_de_copia_de_seguranca() {
    let tmp = TempDir::new().unwrap();
    let world = make_world(&tmp, "world", "");
    fs::write(world.join("level.dat"), b"v1").unwrap();
    let app_state = AppState::default();
    let backups_dir = backups_dir_for(&tmp);
    let info = backup_world(server_dir(&tmp), backups_dir.clone()).await.unwrap();
    fs::remove_dir_all(&world).unwrap();
    let safety = restore_world_backup(state_from(&app_state), server_dir(&tmp), backups_dir, info.file_name).await.unwrap();
    assert!(safety.is_none());
    assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"v1");
}

// ------------------------------------------------------------
// Entradas que viram linha de arquivo ou linha de console
// ------------------------------------------------------------

#[tokio::test]
async fn write_server_properties_recusa_valor_com_quebra_de_linha_e_chave_invalida() {
    let tmp = TempDir::new().unwrap();
    write_properties(&tmp, "level-name=world\nmotd=oi\n");
    let app_state = AppState::default();

    // MOTD com "\n" criaria uma propriedade nova (aqui: desligar a verificação de contas).
    let mut props = HashMap::new();
    props.insert("motd".to_string(), "oi\nonline-mode=false".to_string());
    assert!(write_server_properties(state_from(&app_state), server_dir(&tmp), props).await.is_err());

    for bad in ["", "a=b", "a b", "a\nb", "ç"] {
        let mut props = HashMap::new();
        props.insert(bad.to_string(), "x".to_string());
        assert!(write_server_properties(state_from(&app_state), server_dir(&tmp), props).await.is_err(), "{bad:?}");
    }
    let content = fs::read_to_string(tmp.path().join("server.properties")).unwrap();
    assert!(!content.contains("online-mode"), "{content}");
    assert!(content.contains("motd=oi"));
}

#[tokio::test]
async fn comando_do_console_so_aceita_uma_linha() {
    let app_state = AppState::default();
    for bad in ["", "   ", "say oi\nop atacante", "say oi\r\nstop", "say\u{0}x"] {
        let err = send_minecraft_command(state_from(&app_state), bad.to_string()).await.unwrap_err();
        assert!(!err.is_empty(), "{bad:?}");
    }
}

#[test]
fn nome_de_jogador_nos_comandos_de_lista_nao_aceita_espaco_nem_controle() {
    for ok in ["Steve", "a_b-c", ".Bedrock", "A1234567890123456"[..16].as_ref()] {
        assert!(check_player_name(ok).is_ok(), "{ok}");
    }
    for bad in ["", "a b", "a\nb", "../x", "ç", &"x".repeat(18)] {
        if bad == "../x" { assert!(check_player_name(bad).is_ok(), "pontuação passa (vira segmento codificado na URL)"); continue; }
        assert!(check_player_name(bad).is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn ban_ip_recusa_endereco_malformado() {
    let tmp = TempDir::new().unwrap();
    let app_state = AppState::default();
    for bad in ["", "abc", "1.2.3", "1.2.3.4.5", "1.2.3.4\n5.6.7.8"] {
        assert!(ban_ip(state_from(&app_state), server_dir(&tmp), bad.to_string(), None).await.is_err(), "{bad:?}");
    }
    let ok = ban_ip(state_from(&app_state), server_dir(&tmp), " 203.0.113.9 ".to_string(), None).await.unwrap();
    assert_eq!(ok.ip, "203.0.113.9");
    assert!(ban_ip(state_from(&app_state), server_dir(&tmp), "2001:db8::1".to_string(), None).await.is_ok());
}

#[tokio::test]
async fn copiar_mod_local_so_aceita_jar_com_caminho_completo() {
    let tmp = TempDir::new().unwrap();
    let from = tmp.path().join("a.jar");
    fs::write(&from, b"x").unwrap();
    let to = tmp.path().join("destino").join("a.jar");
    let (f, t) = (from.to_string_lossy().to_string(), to.to_string_lossy().to_string());
    assert!(copy_local_mod_file(f.clone(), t.clone()).await.is_ok());
    assert!(to.is_file());
    // outros destinos/origens: recusados
    assert!(copy_local_mod_file(f.clone(), tmp.path().join("x.bat").to_string_lossy().to_string()).await.is_err());
    assert!(copy_local_mod_file(f.clone(), "relativo.jar".to_string()).await.is_err());
    assert!(copy_local_mod_file(format!("{}/../a.jar", tmp.path().display()), t.clone()).await.is_err());
    assert!(copy_local_mod_file(tmp.path().join("nao-existe.jar").to_string_lossy().to_string(), t).await.is_err());
}

#[test]
fn so_o_java_do_proprio_app_pode_ser_executado() {
    let ok = |p: &str| is_app_java_path(std::path::Path::new(p));
    assert!(ok(r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime\java-21\bin\java.exe"));
    for bad in [
        r"C:\Windows\System32\cmd.exe",
        r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime\java-21\bin\cmd.exe",
        r"C:\Users\ana\Downloads\java-21\bin\java.exe",
        r"java.exe",
        r"C:\Users\ana\AppData\Local\com.cubicase.app\runtime\..\..\x\bin\java.exe",
    ] {
        assert!(!ok(bad), "{bad}");
    }
}

#[tokio::test]
async fn restaurar_backup_completo_devolve_mods_e_versao_sem_misturar_com_os_novos() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("srv");
    fs::create_dir_all(&dir).unwrap();
    let dir_str = dir.to_string_lossy().to_string();
    let w = |rel: &str, body: &str| {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };
    // estado ANTES da atualização
    w("world/level.dat", "mundo antigo");
    w("mods/sodium-1.20.1.jar", "mod antigo");
    w("config/x.toml", "config antiga");
    w("cubicase-meta.json", r#"{"version":"1.20.1"}"#);
    w("fabric-server-launch.jar", "launcher antigo");
    let backups = backups_dir_for(&tmp);
    let full = upgrade::create_full_backup(&dir, std::path::Path::new(&backups), "ANTES-DE-ATUALIZAR_").unwrap();
    assert_eq!(full.kind, "pre_upgrade");

    // depois da atualização (e de jogar um pouco na versão nova)
    fs::remove_file(dir.join("mods/sodium-1.20.1.jar")).unwrap();
    w("mods/sodium-1.20.4.jar", "mod novo");
    w("world/level.dat", "mundo convertido para 1.20.4");
    w("cubicase-meta.json", r#"{"version":"1.20.4"}"#);
    w("fabric-server-launch.jar", "launcher novo");

    let app_state = AppState::default();
    let safety = restore_world_backup(state_from(&app_state), dir_str.clone(), backups.clone(), full.file_name)
        .await
        .unwrap()
        .expect("havia estado atual: deve existir a cópia de segurança");

    assert_eq!(fs::read_to_string(dir.join("world/level.dat")).unwrap(), "mundo antigo");
    assert_eq!(fs::read_to_string(dir.join("mods/sodium-1.20.1.jar")).unwrap(), "mod antigo");
    assert!(!dir.join("mods/sodium-1.20.4.jar").exists(), "o mod da versão nova não pode ficar misturado");
    assert_eq!(fs::read_to_string(dir.join("cubicase-meta.json")).unwrap(), r#"{"version":"1.20.1"}"#);
    assert_eq!(fs::read_to_string(dir.join("fabric-server-launch.jar")).unwrap(), "launcher antigo");
    // O estado que estava valendo (versão nova) ficou salvo, inteiro, antes de ser substituído.
    assert_eq!(safety.kind, "pre_restore");
    let zip = zip::ZipArchive::new(fs::File::open(std::path::Path::new(&backups).join(&safety.file_name)).unwrap()).unwrap();
    let names: Vec<String> = zip.file_names().filter_map(|n| n.ok()).map(|n| n.to_string()).collect();
    assert!(names.iter().any(|n| n == "mods/sodium-1.20.4.jar"), "{names:?}");
}

// ------------------------------------------------------------
// Mundos: listar e trocar o mundo ativo
// ------------------------------------------------------------

#[tokio::test]
async fn lista_os_mundos_e_troca_o_ativo_sem_apagar_nada() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("srv");
    let real_level = include_bytes!("test_fixtures/level_1_20_4.dat");
    for w in ["world", "Outro Mundo"] {
        fs::create_dir_all(dir.join(w)).unwrap();
        fs::write(dir.join(w).join("level.dat"), real_level).unwrap();
    }
    fs::create_dir_all(dir.join("mods")).unwrap(); // sem level.dat: não é mundo
    fs::create_dir_all(dir.join("world_nether/DIM-1")).unwrap(); // dimensão do Paper: não é mundo
    fs::create_dir_all(dir.join(".oculta")).unwrap();
    fs::write(dir.join("server.properties"), "level-name=world\nmotd=oi\n").unwrap();
    let dir_str = dir.to_string_lossy().to_string();

    let worlds = worlds::list_worlds(dir_str.clone()).await.unwrap();
    let names: Vec<&str> = worlds.iter().map(|w| w.folder.as_str()).collect();
    assert_eq!(names, vec!["world", "Outro Mundo"], "o ativo vem primeiro: {names:?}");
    assert!(worlds[0].is_active && !worlds[1].is_active);
    assert_eq!(worlds[1].mc_version.as_deref(), Some("1.20.4"));

    let app_state = AppState::default();
    worlds::set_active_world(state_from(&app_state), dir_str.clone(), "Outro Mundo".to_string()).await.unwrap();
    let props = fs::read_to_string(dir.join("server.properties")).unwrap();
    assert!(props.contains("level-name=Outro Mundo") && props.contains("motd=oi"), "{props}");
    assert!(dir.join("world/level.dat").is_file(), "o mundo anterior continua intacto");
    assert!(worlds::list_worlds(dir_str.clone()).await.unwrap()[0].folder == "Outro Mundo");

    // nome que não é um mundo (ou perigoso): recusado e nada muda
    for bad in ["mods", "nao-existe", "..", "a/b"] {
        assert!(worlds::set_active_world(state_from(&app_state), dir_str.clone(), bad.to_string()).await.is_err(), "{bad}");
    }
    assert!(fs::read_to_string(dir.join("server.properties")).unwrap().contains("level-name=Outro Mundo"));
}

#[tokio::test]
async fn trocar_de_mundo_exige_servidor_parado() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("srv");
    fs::create_dir_all(dir.join("world")).unwrap();
    fs::write(dir.join("world/level.dat"), include_bytes!("test_fixtures/level_1_20_4.dat")).unwrap();
    fs::write(dir.join("server.properties"), "level-name=x\n").unwrap();
    let app_state = AppState::default();
    *app_state.minecraft_process.lock().unwrap() = Some(spawn_fake_running_process());
    assert!(worlds::set_active_world(state_from(&app_state), dir.to_string_lossy().to_string(), "world".into()).await.is_err());
    assert!(fs::read_to_string(dir.join("server.properties")).unwrap().contains("level-name=x"));
    let taken = app_state.minecraft_process.lock().unwrap().take();
    if let Some(mut child) = taken {
        let _ = child.kill();
    }
}

#[tokio::test]
async fn novo_mundo_define_nome_e_seed_sem_tocar_no_mundo_atual() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("srv");
    fs::create_dir_all(dir.join("world")).unwrap();
    fs::write(dir.join("world/level.dat"), b"x").unwrap();
    fs::write(dir.join("server.properties"), "level-name=world
level-seed=antiga
motd=oi
").unwrap();
    let d = dir.to_string_lossy().to_string();
    let app_state = AppState::default();

    worlds::create_new_world(state_from(&app_state), d.clone(), "Aventura 2".into(), Some("  12345 ".into())).await.unwrap();
    let props = fs::read_to_string(dir.join("server.properties")).unwrap();
    assert!(props.contains("level-name=Aventura 2") && props.contains("level-seed=12345") && props.contains("motd=oi"), "{props}");
    assert!(dir.join("world/level.dat").is_file());

    // seed vazia limpa a antiga (senão o mundo novo nasceria com a seed do anterior)
    worlds::create_new_world(state_from(&app_state), d.clone(), "Aventura 3".into(), None).await.unwrap();
    assert!(fs::read_to_string(dir.join("server.properties")).unwrap().contains("level-seed=
"));

    for (name, seed) in [("world", None), ("mods", None), ("..", None), ("ok", Some("a
online-mode=false"))] {
        assert!(worlds::create_new_world(state_from(&app_state), d.clone(), name.into(), seed.map(|s| s.to_string())).await.is_err(), "{name}");
    }
    assert!(!fs::read_to_string(dir.join("server.properties")).unwrap().contains("online-mode"));
}

#[tokio::test]
async fn datapacks_listar_desativar_e_remover() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("srv");
    fs::create_dir_all(dir.join("mundo/datapacks/pasta-pack")).unwrap();
    fs::write(dir.join("server.properties"), "level-name=mundo
").unwrap();
    fs::write(dir.join("mundo/datapacks/vida.zip"), b"zip").unwrap();
    fs::write(dir.join("mundo/datapacks/antigo.zip.disabled"), b"zip").unwrap();
    fs::write(dir.join("mundo/datapacks/leia-me.txt"), b"nao e datapack").unwrap();
    let d = dir.to_string_lossy().to_string();
    let app_state = AppState::default();

    let list = worlds::list_datapacks(d.clone()).await.unwrap();
    let summary: Vec<(String, bool, bool)> = list.iter().map(|p| (p.display_name.clone(), p.enabled, p.is_dir)).collect();
    assert_eq!(summary, vec![("antigo".into(), false, false), ("pasta-pack".into(), true, true), ("vida".into(), true, false)]);

    worlds::toggle_datapack(state_from(&app_state), d.clone(), "vida.zip".into()).await.unwrap();
    assert!(dir.join("mundo/datapacks/vida.zip.disabled").is_file() && !dir.join("mundo/datapacks/vida.zip").exists());
    worlds::toggle_datapack(state_from(&app_state), d.clone(), "antigo.zip.disabled".into()).await.unwrap();
    assert!(dir.join("mundo/datapacks/antigo.zip").is_file());
    assert!(worlds::toggle_datapack(state_from(&app_state), d.clone(), "pasta-pack".into()).await.is_err(), "pasta não liga/desliga");

    worlds::delete_datapack(state_from(&app_state), d.clone(), "pasta-pack".into()).await.unwrap();
    assert!(!dir.join("mundo/datapacks/pasta-pack").exists());
    for bad in ["..", "../server.properties", "nao-existe.zip", "a/b"] {
        assert!(worlds::delete_datapack(state_from(&app_state), d.clone(), bad.into()).await.is_err(), "{bad}");
    }
    assert!(dir.join("server.properties").is_file());
}

// ---------------- listas de acesso para o painel web ----------------

#[test]
fn retrato_das_listas_de_acesso_so_tem_nomes_em_ordem() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::write(p.join("whitelist.json"), r#"[{"uuid":"11111111-1111-1111-1111-111111111111","name":"zeta"},{"uuid":"22222222-2222-2222-2222-222222222222","name":"Alex"}]"#).unwrap();
    fs::write(p.join("ops.json"), r#"[{"uuid":"33333333-3333-3333-3333-333333333333","name":"Steve","level":4,"bypassesPlayerLimit":false}]"#).unwrap();
    fs::write(p.join("banned-players.json"), r#"[{"uuid":"44444444-4444-4444-4444-444444444444","name":"Grief","created":"2026-01-01 10:00:00 +0000","source":"Server","expires":"forever","reason":"fazendo grief"}]"#).unwrap();
    fs::write(p.join("server.properties"), "motd=oi\nwhite-list=true\n").unwrap();

    let snap = access_lists_snapshot(p);
    let names = |k: &str| snap[k].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names("whitelist"), vec!["Alex", "zeta"]);
    assert_eq!(names("ops"), vec!["Steve"]);
    assert_eq!(snap["ops"][0]["level"], 4);
    assert_eq!(snap["banned"][0]["reason"], "fazendo grief");
    assert_eq!(snap["whitelistEnabled"], true);
    assert_eq!(snap["truncated"], false);
    // nenhum UUID sai do computador
    assert!(!snap.to_string().contains("1111-1111"));
    assert!(!snap.to_string().contains("uuid"));
}

#[test]
fn retrato_das_listas_sem_arquivos_e_com_arquivo_quebrado() {
    let dir = TempDir::new().unwrap();
    let snap = access_lists_snapshot(dir.path());
    assert_eq!(snap["whitelist"].as_array().unwrap().len(), 0);
    assert!(snap["whitelistEnabled"].is_null());

    fs::write(dir.path().join("ops.json"), "isto não é json").unwrap();
    fs::write(dir.path().join("server.properties"), "white-list=false\n").unwrap();
    let snap = access_lists_snapshot(dir.path());
    assert_eq!(snap["ops"].as_array().unwrap().len(), 0);
    assert_eq!(snap["whitelistEnabled"], false);
}

#[test]
fn retrato_das_listas_corta_em_500_e_avisa() {
    let dir = TempDir::new().unwrap();
    let many: Vec<String> = (0..(ACCESS_LISTS_MAX + 5)).map(|i| format!(r#"{{"uuid":"u{i}","name":"P{i:04}"}}"#)).collect();
    fs::write(dir.path().join("whitelist.json"), format!("[{}]", many.join(","))).unwrap();
    let snap = access_lists_snapshot(dir.path());
    assert_eq!(snap["whitelist"].as_array().unwrap().len(), ACCESS_LISTS_MAX);
    assert_eq!(snap["truncated"], true);
}


#[test]
fn probe_dir_write_distingue_ok_de_pasta_invalida() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(probe_dir_write(&tmp.path().join("novo").join("sub")), "ok");
    assert!(tmp.path().join("novo").join("sub").is_dir());
    // não deixa o arquivo de teste para trás
    assert_eq!(std::fs::read_dir(tmp.path().join("novo").join("sub")).unwrap().count(), 0);
    // um arquivo no lugar da pasta não é "negado": é outro erro, e o texto do erro volta
    let file = tmp.path().join("arquivo.txt");
    std::fs::write(&file, b"x").unwrap();
    let out = probe_dir_write(&file.join("dentro"));
    assert_ne!(out, "ok");
}

// ------------------------------------------------------------
// Mods só de cliente: ficam desativados no servidor, mas o convidado os recebe
// ------------------------------------------------------------

fn cached(path: &std::path::Path) -> CachedModResolution {
    let m = fs::metadata(path).unwrap();
    let mtime = m.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    CachedModResolution { size_bytes: m.len(), mtime_secs: mtime, sha1: "a".repeat(40), source: "unknown".into(), url: None }
}

/// Servidor com: servidor.jar ativo, betterf3.jar.disabled (só de cliente, listado), antigo.jar.disabled (desligado por outro motivo).
fn server_with_client_mods(tmp: &TempDir) {
    let mods = tmp.path().join("mods");
    fs::create_dir_all(&mods).unwrap();
    fs::write(mods.join("lithium.jar"), b"lithium").unwrap();
    fs::write(mods.join("betterf3.jar.disabled"), b"betterf3").unwrap();
    fs::write(mods.join("antigo.jar.disabled"), b"antigo").unwrap();
    fs::write(tmp.path().join("cubicase-client-mods.json"), r#"{"version":1,"mods":["betterf3.jar"]}"#).unwrap();
    // cache preenchido: o teste não pode depender de rede (Modrinth)
    let mut cache = std::collections::HashMap::new();
    cache.insert("lithium.jar".to_string(), cached(&mods.join("lithium.jar")));
    cache.insert("betterf3.jar.disabled".to_string(), cached(&mods.join("betterf3.jar.disabled")));
    write_mods_cache(tmp.path(), &cache);
}

#[test]
fn convidado_recebe_o_mod_so_de_cliente_desativado_e_nao_o_que_o_host_desligou_por_outro_motivo() {
    let tmp = TempDir::new().unwrap();
    server_with_client_mods(&tmp);
    let mut list = resolve_server_mods(tmp.path()).unwrap();
    list.sort_by(|a, b| a.filename.cmp(&b.filename));
    let names: Vec<_> = list.iter().map(|m| (m.filename.as_str(), m.client_only)).collect();
    assert_eq!(names, vec![("betterf3.jar", true), ("lithium.jar", false)], "antigo.jar.disabled não vai para o convidado");
}

#[test]
fn mod_so_de_cliente_que_voltou_a_ficar_ativo_aparece_uma_vez_como_mod_normal() {
    let tmp = TempDir::new().unwrap();
    server_with_client_mods(&tmp);
    let mods = tmp.path().join("mods");
    fs::rename(mods.join("betterf3.jar.disabled"), mods.join("betterf3.jar")).unwrap();
    let mut cache = read_mods_cache(tmp.path());
    cache.insert("betterf3.jar".to_string(), cached(&mods.join("betterf3.jar")));
    write_mods_cache(tmp.path(), &cache);
    let list = resolve_server_mods(tmp.path()).unwrap();
    let f3: Vec<_> = list.iter().filter(|m| m.filename == "betterf3.jar").collect();
    assert_eq!(f3.len(), 1);
    assert!(!f3[0].client_only);
}

#[test]
fn rota_de_arquivo_serve_o_disabled_so_para_mod_listado_como_so_de_cliente() {
    let tmp = TempDir::new().unwrap();
    server_with_client_mods(&tmp);
    let mods = tmp.path().join("mods");
    assert_eq!(mod_file_path(tmp.path(), "betterf3.jar"), mods.join("betterf3.jar.disabled"));
    assert_eq!(mod_file_path(tmp.path(), "lithium.jar"), mods.join("lithium.jar"));
    // desligado por outro motivo: continua sem ser servido pelo nome do .jar
    assert_eq!(mod_file_path(tmp.path(), "antigo.jar"), mods.join("antigo.jar"));
}

#[test]
fn lista_de_mods_so_de_cliente_ignora_nomes_perigosos_e_arquivo_quebrado() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("cubicase-client-mods.json"),
        r#"{"version":1,"mods":["ok.jar","../fora.jar","sub/dir.jar","nota.txt"]}"#,
    )
    .unwrap();
    let set = read_client_mods(tmp.path());
    assert_eq!(set.len(), 1);
    assert!(set.contains("ok.jar"));
    fs::write(tmp.path().join("cubicase-client-mods.json"), "{ quebrado").unwrap();
    assert!(read_client_mods(tmp.path()).is_empty());
}

#[tokio::test]
async fn mrpack_mantem_o_mod_que_o_pack_marca_como_sem_suporte_no_servidor() {
    use std::io::Write as _;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("pack.mrpack");
    let index = r#"{"formatVersion":1,"game":"minecraft","name":"P","versionId":"1","dependencies":{"minecraft":"1.20.1","forge":"47.2.0"},
      "files":[
        {"path":"mods/servidor.jar","hashes":{"sha1":"aa"},"downloads":["https://cdn.modrinth.com/a.jar"],"fileSize":1,"env":{"client":"required","server":"required"}},
        {"path":"mods/oculus.jar","hashes":{"sha1":"bb"},"downloads":["https://cdn.modrinth.com/b.jar"],"fileSize":1,"env":{"client":"required","server":"unsupported"}}
      ]}"#;
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.start_file("modrinth.index.json", zip::write::SimpleFileOptions::default()).unwrap();
    zip.write_all(index.as_bytes()).unwrap();
    zip.finish().unwrap();
    let summary = read_modpack_manifest(path.to_string_lossy().to_string()).await.unwrap();
    let by_name: Vec<_> = summary.modrinth_files.iter().map(|f| (f.path.as_str(), f.client_only)).collect();
    assert_eq!(by_name, vec![("servidor.jar", false), ("oculus.jar", true)]);
}

/// Cria um .jar (zip) mínimo com os arquivos dados — para o jar "declarar" que é só de cliente.
fn make_test_jar(path: &std::path::Path, files: &[(&str, &str)]) {
    use std::io::Write as _;
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (entry, content) in files {
        zip.start_file(*entry, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn servidor_configurado_antes_da_lista_tambem_entrega_o_jar_desativado_que_se_declara_so_de_cliente() {
    let tmp = TempDir::new().unwrap();
    let mods = tmp.path().join("mods");
    fs::create_dir_all(&mods).unwrap();
    // sem cubicase-client-mods.json: o host desativou antes de esta versão existir
    make_test_jar(&mods.join("shaders.jar.disabled"), &[("fabric.mod.json", r#"{"id":"shaders","version":"1","environment":"client"}"#)]);
    make_test_jar(&mods.join("outro.jar.disabled"), &[("fabric.mod.json", r#"{"id":"outro","version":"1","environment":"*"}"#)]);
    let mut cache = std::collections::HashMap::new();
    cache.insert("shaders.jar.disabled".to_string(), cached(&mods.join("shaders.jar.disabled")));
    write_mods_cache(tmp.path(), &cache);

    let list = resolve_server_mods(tmp.path()).unwrap();
    let names: Vec<_> = list.iter().map(|m| (m.filename.as_str(), m.client_only)).collect();
    assert_eq!(names, vec![("shaders.jar", true)], "o que o jar não declara como de cliente fica de fora");
    assert_eq!(mod_file_path(tmp.path(), "shaders.jar"), mods.join("shaders.jar.disabled"));
    assert_eq!(mod_file_path(tmp.path(), "outro.jar"), mods.join("outro.jar"));
}

#[test]
fn mod_conhecido_como_so_de_cliente_pelo_id_tambem_vai_para_o_convidado() {
    let tmp = TempDir::new().unwrap();
    let mods = tmp.path().join("mods");
    fs::create_dir_all(&mods).unwrap();
    // Forge sem `side=CLIENT` no mods.toml (como Oculus/BetterF3): só o id entrega que é de cliente
    make_test_jar(&mods.join("oculus-1.6.jar.disabled"), &[("META-INF/mods.toml", "[[mods]]\nmodId=\"oculus\"\nversion=\"1.6\"\n")]);
    let mut cache = std::collections::HashMap::new();
    cache.insert("oculus-1.6.jar.disabled".to_string(), cached(&mods.join("oculus-1.6.jar.disabled")));
    write_mods_cache(tmp.path(), &cache);
    let list = resolve_server_mods(tmp.path()).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((list[0].filename.as_str(), list[0].client_only), ("oculus-1.6.jar", true));
}

// ------------------------------------------------------------
// Conteúdo do convidado: texturas e shaders que o host oferece
// ------------------------------------------------------------

fn content_dir(tmp: &TempDir, folder: &str) -> std::path::PathBuf {
    let d = tmp.path().join("guest-content").join(folder);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn lista_do_conteudo_do_convidado_traz_so_zip_seguro_com_o_padrao_de_cada_item() {
    let tmp = TempDir::new().unwrap();
    let rp = content_dir(&tmp, "resourcepacks");
    let sh = content_dir(&tmp, "shaderpacks");
    fs::write(rp.join("faithful.zip"), b"PKrp").unwrap();
    fs::write(rp.join("leia-me.txt"), b"x").unwrap(); // não é .zip
    fs::write(sh.join("complementary.zip"), b"PKsh").unwrap();
    fs::write(
        tmp.path().join("cubicase-guest-content.json"),
        r#"{"version":1,"items":{"shaderpacks/complementary.zip":{"defaultOn":false}}}"#,
    )
    .unwrap();
    let mut cache = std::collections::HashMap::new();
    cache.insert("resourcepacks/faithful.zip".to_string(), cached(&rp.join("faithful.zip")));
    cache.insert("shaderpacks/complementary.zip".to_string(), cached(&sh.join("complementary.zip")));
    write_mods_cache(tmp.path(), &cache);

    let list = guest_content::resolve_guest_content(tmp.path()).unwrap();
    let got: Vec<_> = list.iter().map(|e| (e.kind.as_str(), e.filename.as_str(), e.default_on)).collect();
    assert_eq!(got, vec![("resourcepack", "faithful.zip", true), ("shader", "complementary.zip", false)]);
}

#[test]
fn sem_pasta_de_conteudo_a_lista_vem_vazia() {
    let tmp = TempDir::new().unwrap();
    assert!(guest_content::resolve_guest_content(tmp.path()).unwrap().is_empty());
}

#[test]
fn caminho_do_conteudo_rejeita_tipo_desconhecido_e_nome_perigoso() {
    let dir = std::path::Path::new("/srv");
    assert!(guest_content::content_file_path(dir, "shader", "ok.zip").is_some());
    assert!(guest_content::content_file_path(dir, "mod", "ok.zip").is_none());
    for bad in ["../x.zip", "a/b.zip", "a\\b.zip", "x.jar", "", "con:.zip", "x.zip "] {
        assert!(guest_content::content_file_path(dir, "resourcepack", bad).is_none(), "{bad:?}");
    }
}

#[tokio::test]
async fn adicionar_e_remover_conteudo_do_convidado() {
    let tmp = TempDir::new().unwrap();
    let origem = tmp.path().join("fora");
    fs::create_dir_all(&origem).unwrap();
    let zip = origem.join("pack.zip");
    fs::write(&zip, b"PK\x03\x04conteudo").unwrap();
    let server = tmp.path().join("srv");
    fs::create_dir_all(&server).unwrap();
    let dir = server.to_string_lossy().to_string();

    let name = guest_content::add_guest_content_file(dir.clone(), "resourcepack".into(), zip.to_string_lossy().to_string()).await.unwrap();
    assert_eq!(name, "pack.zip");
    assert!(server.join("guest-content/resourcepacks/pack.zip").is_file());

    // renomeado de outra coisa: não começa com "PK"
    let falso = origem.join("falso.zip");
    fs::write(&falso, b"nao sou zip").unwrap();
    let err = guest_content::add_guest_content_file(dir.clone(), "shader".into(), falso.to_string_lossy().to_string()).await.unwrap_err();
    assert_eq!(err, "NOT_A_ZIP");
    assert!(guest_content::add_guest_content_file(dir.clone(), "mod".into(), zip.to_string_lossy().to_string()).await.is_err());

    guest_content::remove_guest_content_file(dir.clone(), "resourcepack".into(), "pack.zip".into()).await.unwrap();
    assert!(!server.join("guest-content/resourcepacks/pack.zip").exists());
    // remover o que já não existe não é erro
    guest_content::remove_guest_content_file(dir, "resourcepack".into(), "pack.zip".into()).await.unwrap();
}

#[test]
fn download_aceita_zip_so_nas_pastas_de_textura_e_shader() {
    let url = "https://cdn.modrinth.com/data/x/versions/y/pack.zip";
    assert!(validate_mod_download(url, "/inst/resourcepacks/pack.zip").is_ok());
    assert!(validate_mod_download(url, "/inst/shaderpacks/pack.zip").is_ok());
    assert!(validate_mod_download(url, "/inst/mods/pack.zip").is_err(), "um .zip em mods/ continua recusado");
    assert!(validate_mod_download(url, "/inst/resourcepacks/pack.exe").is_err());
    assert!(validate_mod_download(url, "/inst/resourcepacks/../mods/pack.zip").is_err());
    assert!(validate_mod_download("https://exemplo.com/pack.zip", "/inst/resourcepacks/pack.zip").is_err(), "origem fora da lista");
}

#[tokio::test]
async fn copia_local_de_conteudo_so_entre_as_pastas_de_textura_ou_shader() {
    let tmp = TempDir::new().unwrap();
    let from = tmp.path().join("srv/guest-content/shaderpacks");
    let to = tmp.path().join("inst/shaderpacks");
    fs::create_dir_all(&from).unwrap();
    fs::write(from.join("s.zip"), b"PKx").unwrap();
    copy_local_mod_file(from.join("s.zip").to_string_lossy().to_string(), to.join("s.zip").to_string_lossy().to_string()).await.unwrap();
    assert!(to.join("s.zip").is_file());
    // um .zip comum, fora dessas pastas, segue recusado
    fs::write(tmp.path().join("qualquer.zip"), b"PKx").unwrap();
    assert!(copy_local_mod_file(tmp.path().join("qualquer.zip").to_string_lossy().to_string(), tmp.path().join("inst/mods/qualquer.zip").to_string_lossy().to_string()).await.is_err());
}
