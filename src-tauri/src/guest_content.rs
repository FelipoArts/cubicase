//! Conteúdo do convidado: texturas (resource packs) e shaders que o host quer que o convidado receba em
//! "Preparar e jogar".
//!
//! Ficam em `<servidor>/guest-content/resourcepacks|shaderpacks/*.zip`; o servidor nunca os carrega (só o jogo do
//! convidado usa). Mesma ideia da lista de mods (GET /mods): cada arquivo sai com hash e origem, para o convidado
//! baixar da Modrinth quando for o mesmo arquivo e só então do próprio host. O host escolhe se cada item já vem
//! ativado por padrão em `cubicase-guest-content.json` (escrito pela interface).

use super::{hosted_server_dir_for_code, is_plain_absolute_path, modrinth_lookup_by_sha1, query_param, read_mods_cache, respond_json, serve_file_ranged, sha1_of_file, write_mods_cache, CachedModResolution};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub(crate) const CONTENT_DIR: &str = "guest-content";
const META_FILE: &str = "cubicase-guest-content.json";
/// (tipo na interface/API, pasta dentro de guest-content e dentro da instância do jogo)
const FOLDERS: [(&str, &str); 2] = [("resourcepack", "resourcepacks"), ("shader", "shaderpacks")];
/// Textura ou shader de um host é um .zip de dezenas de MB; acima disto algo está errado.
const MAX_CONTENT_BYTES: u64 = 600 * 1024 * 1024;

#[derive(Serialize, Clone, Debug)]
pub(crate) struct GuestContentEntry {
    /// "resourcepack" | "shader"
    pub kind: String,
    pub filename: String,
    pub size_bytes: u64,
    pub sha1: String,
    /// "modrinth" (o mesmo arquivo existe lá, o convidado baixa de lá) | "unknown" (só o host tem)
    pub source: String,
    /// O host quer que o convidado já entre com isto ativado.
    pub default_on: bool,
}

#[derive(Deserialize, Default)]
struct MetaFile {
    #[serde(default)]
    items: HashMap<String, MetaItem>,
}

#[derive(Deserialize, Default)]
struct MetaItem {
    #[serde(default, rename = "defaultOn")]
    default_on: Option<bool>,
}

pub(crate) fn folder_for_kind(kind: &str) -> Option<&'static str> {
    FOLDERS.iter().find(|(k, _)| *k == kind).map(|(_, f)| *f)
}

/// Nome de arquivo aceitável para servir ou gravar: um único componente, `.zip`, sem separadores nem caracteres
/// reservados do Windows.
pub(crate) fn is_safe_content_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 150
        && name.to_lowercase().ends_with(".zip")
        && !name.contains("..")
        && !name.chars().any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

fn read_meta(server_dir: &Path) -> MetaFile {
    std::fs::read_to_string(server_dir.join(META_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn mtime_secs(m: &std::fs::Metadata) -> i64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Lista o que o host oferece aos convidados, com hash e origem. Bloqueante (hash de arquivo e, se houver
/// arquivo novo, uma consulta em lote à Modrinth): chame de uma thread própria.
pub(crate) fn resolve_guest_content(server_dir: &Path) -> Result<Vec<GuestContentEntry>, String> {
    let meta = read_meta(server_dir);
    let mut cache = read_mods_cache(server_dir);
    let mut out: Vec<GuestContentEntry> = Vec::new();
    // (tipo, pasta, arquivo, tamanho, mtime, sha1) dos que precisam de consulta nova à Modrinth
    let mut pending: Vec<(String, &str, String, u64, i64, String)> = Vec::new();

    for (kind, folder) in FOLDERS {
        let dir = server_dir.join(CONTENT_DIR).join(folder);
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            let path = entry.path();
            let Some(filename) = entry.file_name().to_str().map(str::to_string) else { continue };
            if !path.is_file() || !is_safe_content_filename(&filename) {
                continue;
            }
            let Ok(md) = std::fs::metadata(&path) else { continue };
            let default_on = meta.items.get(&format!("{}/{}", folder, filename)).and_then(|i| i.default_on).unwrap_or(true);
            let key = format!("{}/{}", folder, filename);
            if let Some(c) = cache.get(&key) {
                if c.size_bytes == md.len() && c.mtime_secs == mtime_secs(&md) {
                    out.push(GuestContentEntry { kind: kind.into(), filename, size_bytes: md.len(), sha1: c.sha1.clone(), source: c.source.clone(), default_on });
                    continue;
                }
            }
            match sha1_of_file(&path) {
                Ok(sha1) => pending.push((kind.to_string(), folder, filename, md.len(), mtime_secs(&md), sha1)),
                Err(e) => eprintln!("[Registry] Falha ao calcular hash de {}: {}", filename, e),
            }
        }
    }

    if !pending.is_empty() {
        let hashes: Vec<String> = pending.iter().map(|p| p.5.clone()).collect();
        let lookup = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(modrinth_lookup_by_sha1(&hashes)))
            .and_then(|r| r.ok())
            .unwrap_or_default();
        for (kind, folder, filename, size_bytes, mtime, sha1) in pending {
            let source = if lookup.contains_key(&sha1) { "modrinth" } else { "unknown" }.to_string();
            let key = format!("{}/{}", folder, filename);
            cache.insert(key.clone(), CachedModResolution { size_bytes, mtime_secs: mtime, sha1: sha1.clone(), source: source.clone(), url: None });
            let default_on = meta.items.get(&key).and_then(|i| i.default_on).unwrap_or(true);
            out.push(GuestContentEntry { kind, filename, size_bytes, sha1, source, default_on });
        }
        write_mods_cache(server_dir, &cache);
    }

    out.sort_by(|a, b| (a.kind.as_str(), a.filename.to_lowercase()).cmp(&(b.kind.as_str(), b.filename.to_lowercase())));
    Ok(out)
}

/// Caminho de um arquivo de conteúdo dentro do servidor, ou None se tipo/nome não forem válidos.
pub(crate) fn content_file_path(server_dir: &Path, kind: &str, name: &str) -> Option<std::path::PathBuf> {
    let folder = folder_for_kind(kind)?;
    if !is_safe_content_filename(name) {
        return None;
    }
    Some(server_dir.join(CONTENT_DIR).join(folder).join(name))
}

// ------------------------------------------------------------
// Rotas HTTP do host (as mesmas portas da lista de mods)
// ------------------------------------------------------------

/// GET /content?code={shortCode} — o que este host oferece aos convidados.
pub(crate) fn handle_content_list(
    request: tiny_http::Request,
    url: &str,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) {
    let code = query_param(url, "code").unwrap_or_default();
    let Some(dir) = hosted_server_dir_for_code(&code, active_short_code, active_server_dir) else {
        respond_json(request, 404, "{\"error\":\"server_not_hosted\"}");
        return;
    };
    match resolve_guest_content(Path::new(&dir)) {
        Ok(list) => respond_json(request, 200, &serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())),
        Err(e) => {
            eprintln!("[Registry] Falha ao listar conteúdo de {}: {}", dir, e);
            respond_json(request, 500, &format!("{{\"error\":\"{}\"}}", e.replace('"', "'")));
        }
    }
}

/// GET /content/file?code={shortCode}&kind={resourcepack|shader}&name={arquivo.zip} — os bytes de um item.
pub(crate) fn handle_content_file(
    request: tiny_http::Request,
    url: &str,
    active_short_code: &Mutex<Option<String>>,
    active_server_dir: &Mutex<Option<String>>,
) {
    let code = query_param(url, "code").unwrap_or_default();
    let Some(dir) = hosted_server_dir_for_code(&code, active_short_code, active_server_dir) else {
        respond_json(request, 404, "{\"error\":\"server_not_hosted\"}");
        return;
    };
    let kind = query_param(url, "kind").unwrap_or_default();
    let name = query_param(url, "name").unwrap_or_default();
    let Some(path) = content_file_path(Path::new(&dir), &kind, &name) else {
        respond_json(request, 400, "{\"error\":\"invalid_request\"}");
        return;
    };
    // Defesa em profundidade, como em /mods/file: o caminho real precisa continuar dentro de guest-content/.
    let base = Path::new(&dir).join(CONTENT_DIR);
    let (Ok(canon_base), Ok(canon_file)) = (base.canonicalize(), path.canonicalize()) else {
        respond_json(request, 404, "{\"error\":\"content_not_found\"}");
        return;
    };
    if !canon_file.starts_with(&canon_base) || !canon_file.is_file() {
        respond_json(request, 404, "{\"error\":\"content_not_found\"}");
        return;
    }
    serve_file_ranged(request, &canon_file);
}

// ------------------------------------------------------------
// Comandos Tauri
// ------------------------------------------------------------

/// O mesmo que GET /content, direto do disco: usado quando o próprio host joga no seu servidor (não passa pela rede).
#[tauri::command]
pub async fn list_local_guest_content(server_dir: String) -> Result<Vec<GuestContentEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || resolve_guest_content(Path::new(&server_dir)))
        .await
        .map_err(|e| e.to_string())?
}

/// Copia um .zip escolhido pelo host para a pasta do conteúdo do convidado. Devolve o nome do arquivo gravado.
#[tauri::command]
pub async fn add_guest_content_file(server_dir: String, kind: String, src_path: String) -> Result<String, String> {
    let src = Path::new(&src_path);
    let name = src.file_name().and_then(|n| n.to_str()).map(str::to_string).unwrap_or_default();
    if !is_plain_absolute_path(src) || !src.is_file() || !is_safe_content_filename(&name) {
        return Err("INVALID_FILE".into());
    }
    let dest = content_file_path(Path::new(&server_dir), &kind, &name).ok_or_else(|| "INVALID_FILE".to_string())?;
    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let md = std::fs::metadata(&src_path).map_err(|e| e.to_string())?;
        if md.len() == 0 || md.len() > MAX_CONTENT_BYTES {
            return Err("INVALID_SIZE".into());
        }
        // Um .zip de verdade começa com "PK": evita gravar qualquer coisa renomeada.
        let mut head = [0u8; 2];
        use std::io::Read;
        std::fs::File::open(&src_path).and_then(|mut f| f.read_exact(&mut head)).map_err(|e| e.to_string())?;
        if &head != b"PK" {
            return Err("NOT_A_ZIP".into());
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::copy(&src_path, &dest).map_err(|e| e.to_string())?;
        Ok(name)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Tira um item do conteúdo do convidado (apaga o arquivo da pasta do servidor).
#[tauri::command]
pub async fn remove_guest_content_file(server_dir: String, kind: String, file_name: String) -> Result<(), String> {
    let path = content_file_path(Path::new(&server_dir), &kind, &file_name).ok_or_else(|| "INVALID_FILE".to_string())?;
    tauri::async_runtime::spawn_blocking(move || match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    })
    .await
    .map_err(|e| e.to_string())?
}
