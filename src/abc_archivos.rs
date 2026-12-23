//! abcDesk: archivos y logs pedidos por el panel (tareas firmadas por el servidor).
//!
//! - `listar_archivos`: contenido de una carpeta (o las unidades / carpetas raíz si la ruta está vacía).
//! - `listar_logs`: archivos de log conocidos: los de abcDesk y los del sistema.
//! - `enviar_archivos`: sube al servidor los archivos elegidos (máximo 50 MB cada uno).
//!
//! Cada pedido queda registrado en el log del cliente. Sólo se leen archivos que el proceso de abcDesk puede leer.
use hbb_common::log;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const MAX_ENTRADAS: usize = 2000;
const MAX_LOGS: usize = 500;
const MAX_BYTES: u64 = 50 * 1024 * 1024;

fn base(url_latido: &str) -> String {
    url_latido.trim_end_matches("/api/heartbeat").to_owned()
}

fn uuid() -> String {
    crate::encode64(hbb_common::get_uuid())
}

fn fecha(t: Option<SystemTime>) -> Value {
    match t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()) {
        Some(d) => json!(chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, 0).map(|x| x.to_rfc3339())),
        None => Value::Null,
    }
}

fn entrada(p: &Path, nombre: String) -> Option<Value> {
    // Un enlace simbólico se muestra como su destino (si existe).
    let m = std::fs::metadata(p).or_else(|_| std::fs::symlink_metadata(p)).ok()?;
    let dir = m.is_dir();
    Some(json!({
        "nombre": nombre,
        "ruta": p.to_string_lossy(),
        "tipo": if dir { "dir" } else { "archivo" },
        "bytes": if dir { Value::Null } else { json!(m.len()) },
        "modificado": fecha(m.modified().ok()),
    }))
}

/// Unidades (Windows) o carpetas de inicio (macOS / Linux).
fn raices() -> Vec<Value> {
    let mut v = Vec::new();
    #[cfg(windows)]
    for l in b'A'..=b'Z' {
        let r = format!("{}:\\", l as char);
        if Path::new(&r).exists() {
            v.push(json!({ "nombre": r, "ruta": r, "tipo": "dir", "bytes": null, "modificado": null }));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(h) = dirs_home() {
            v.push(json!({ "nombre": format!("Carpeta personal ({})", h.display()), "ruta": h.to_string_lossy(), "tipo": "dir", "bytes": null, "modificado": null }));
        }
        v.push(json!({ "nombre": "/", "ruta": "/", "tipo": "dir", "bytes": null, "modificado": null }));
    }
    let logs = hbb_common::config::Config::log_path();
    v.push(json!({ "nombre": "Logs de abcDesk", "ruta": logs.to_string_lossy(), "tipo": "dir", "bytes": null, "modificado": null }));
    v
}

#[cfg(not(windows))]
fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_dir())
}

fn informar_listado(url: &str, id: &str, tarea: &str, ruta: &str, padre: Option<String>, entradas: Vec<Value>, truncado: bool, error: Option<String>) {
    let cuerpo = json!({
        "id": id, "uuid": uuid(), "tarea": tarea, "ruta": ruta, "padre": padre, "entradas": entradas, "truncado": truncado, "error": error,
    });
    let _ = crate::post_request_sync(format!("{}/api/abc/archivos/listado", base(url)), cuerpo.to_string(), "");
}

/// Contenido de una carpeta: primero las subcarpetas, luego los archivos, por nombre.
pub fn listar(url: &str, d: &Value, id: &str) -> Result<String, String> {
    let tarea = d["id"].as_str().unwrap_or_default();
    let ruta = d["archivos"]["ruta"].as_str().unwrap_or("").trim().to_owned();
    log::info!("abc: el panel pidió listar la carpeta «{}»", if ruta.is_empty() { "(raíz)" } else { &ruta });
    if ruta.is_empty() {
        let v = raices();
        let n = v.len();
        informar_listado(url, id, tarea, "", None, v, false, None);
        return Ok(format!("{n} ubicaciones iniciales."));
    }
    let p = PathBuf::from(&ruta);
    let padre = p.parent().map(|x| x.to_string_lossy().to_string());
    let lectura = match std::fs::read_dir(&p) {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("No se pudo abrir la carpeta: {e}");
            informar_listado(url, id, tarea, &ruta, padre, vec![], false, Some(msg.clone()));
            return Err(msg);
        }
    };
    let mut v: Vec<(bool, String, Value)> = Vec::new();
    let mut truncado = false;
    for e in lectura.flatten() {
        if v.len() >= MAX_ENTRADAS {
            truncado = true;
            break;
        }
        let nombre = e.file_name().to_string_lossy().to_string();
        if let Some(x) = entrada(&e.path(), nombre.clone()) {
            v.push((x["tipo"] == "dir", nombre.to_lowercase(), x));
        }
    }
    v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let n = v.len();
    informar_listado(url, id, tarea, &ruta, padre, v.into_iter().map(|x| x.2).collect(), truncado, None);
    Ok(format!("{n} elementos en {ruta}{}", if truncado { " (lista recortada)" } else { "" }))
}

fn es_log(p: &Path) -> bool {
    let n = p.file_name().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ext = p.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "log" | "txt" | "out" | "err" | "etl") || (n.contains(".log") && !n.ends_with(".gz") && !n.ends_with(".bz2") && !n.ends_with(".zip"))
}

fn recorrer(dir: &Path, etiqueta: &str, rel: &str, prof: u32, v: &mut Vec<(SystemTime, Value)>) {
    let Ok(r) = std::fs::read_dir(dir) else { return };
    for e in r.flatten() {
        if v.len() >= MAX_LOGS * 4 {
            return;
        }
        let p = e.path();
        let nombre = e.file_name().to_string_lossy().to_string();
        let Ok(m) = e.metadata() else { continue };
        let r2 = if rel.is_empty() { nombre.clone() } else { format!("{rel}/{nombre}") };
        if m.is_dir() {
            if prof > 0 {
                recorrer(&p, etiqueta, &r2, prof - 1, v);
            }
        } else if es_log(&p) {
            if let Some(x) = entrada(&p, format!("{etiqueta} › {r2}")) {
                v.push((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), x));
            }
        }
    }
}

/// Logs conocidos: los de abcDesk y los del sistema, del más reciente al más antiguo.
pub fn listar_logs(url: &str, d: &Value, id: &str) -> Result<String, String> {
    let tarea = d["id"].as_str().unwrap_or_default();
    log::info!("abc: el panel pidió el listado de logs del equipo");
    let mut lugares: Vec<(String, PathBuf, u32)> = vec![("abcDesk".into(), hbb_common::config::Config::log_path(), 3)];
    #[cfg(target_os = "macos")]
    {
        lugares.push(("Sistema (/var/log)".into(), PathBuf::from("/var/log"), 2));
        lugares.push(("Sistema (/Library/Logs)".into(), PathBuf::from("/Library/Logs"), 2));
        if let Some(h) = dirs_home() {
            lugares.push(("Usuario (~/Library/Logs)".into(), h.join("Library/Logs"), 2));
        }
    }
    #[cfg(target_os = "linux")]
    lugares.push(("Sistema (/var/log)".into(), PathBuf::from("/var/log"), 2));
    #[cfg(windows)]
    {
        let win = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        lugares.push(("Windows\\Logs".into(), PathBuf::from(format!("{win}\\Logs")), 2));
        lugares.push(("Windows\\System32\\LogFiles".into(), PathBuf::from(format!("{win}\\System32\\LogFiles")), 2));
        lugares.push(("Windows\\Panther".into(), PathBuf::from(format!("{win}\\Panther")), 1));
        if let Ok(pd) = std::env::var("ProgramData") {
            lugares.push(("ProgramData\\abcDesk".into(), PathBuf::from(format!("{pd}\\abcDesk")), 3));
        }
    }
    let mut v: Vec<(SystemTime, Value)> = Vec::new();
    for (etiqueta, dir, prof) in &lugares {
        recorrer(dir, etiqueta, "", *prof, &mut v);
    }
    v.sort_by(|a, b| b.0.cmp(&a.0));
    let truncado = v.len() > MAX_LOGS;
    v.truncate(MAX_LOGS);
    let n = v.len();
    informar_listado(url, id, tarea, "", None, v.into_iter().map(|x| x.1).collect(), truncado, None);
    Ok(format!("{n} archivos de log encontrados."))
}

/// Codifica la ruta para la cabecera (bytes UTF-8 fuera de lo seguro como %XX).
fn codificar(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// Sube al servidor los archivos pedidos. Informa cuántos se enviaron y por qué falló cada uno de los demás.
pub fn enviar(url: &str, d: &Value, id: &str) -> Result<String, String> {
    let tarea = d["id"].as_str().unwrap_or_default();
    let max = d["archivos"]["maxBytes"].as_u64().unwrap_or(MAX_BYTES).min(MAX_BYTES);
    let rutas: Vec<String> = d["archivos"]["rutas"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str().map(|s| s.to_owned())).take(20).collect();
    if rutas.is_empty() {
        return Err("No se indicaron archivos.".into());
    }
    log::info!("abc: el panel pidió {} archivo(s) del equipo: {}", rutas.len(), rutas.join(", "));
    // abcDesk: sólo HTTPS, con el certificado validado.
    let cliente = reqwest::blocking::Client::builder().use_rustls_tls().https_only(true).timeout(Duration::from_secs(300)).build().map_err(|e| e.to_string())?;
    let (mut ok, mut fallas) = (0, Vec::new());
    for r in &rutas {
        let p = Path::new(r);
        let res: Result<(), String> = (|| {
            let m = std::fs::metadata(p).map_err(|e| format!("no se puede leer ({e})"))?;
            if !m.is_file() {
                return Err("no es un archivo".into());
            }
            if m.len() > max {
                return Err(format!("supera {} MB", max / 1024 / 1024));
            }
            let datos = std::fs::read(p).map_err(|e| format!("no se puede leer ({e})"))?;
            let resp = cliente
                .post(format!("{}/api/abc/archivos/subida", base(url)))
                .header("x-abc-id", id)
                .header("x-abc-uuid", uuid())
                .header("x-abc-tarea", tarea)
                .header("x-abc-ruta", codificar(r))
                .header("content-type", "application/octet-stream")
                .body(datos)
                .send()
                .map_err(|e| format!("error de red ({e})"))?;
            let v: Value = resp.json().unwrap_or(Value::Null);
            if v["ok"].as_bool() == Some(true) { Ok(()) } else { Err(v["motivo"].as_str().unwrap_or("rechazado por el servidor").to_owned()) }
        })();
        match res {
            Ok(()) => ok += 1,
            Err(e) => {
                log::warn!("abc: no se envió {r}: {e}");
                fallas.push(format!("{}: {e}", p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| r.clone())));
            }
        }
    }
    let resumen = format!("{ok} de {} archivo(s) enviados.{}", rutas.len(), if fallas.is_empty() { String::new() } else { format!(" {}", fallas.join("; ")) });
    if ok == 0 { Err(resumen) } else { Ok(resumen) }
}
