//! abcDesk: control de cumplimiento (compliance).
//!
//! Las políticas (aplicaciones que el equipo debe tener instaladas y, si corresponde, en ejecución) se definen en el
//! servidor central. El latido trae sólo la versión del listado; el cliente lo descarga cuando está en línea y la
//! versión cambió (no lo consulta de forma recurrente). El último listado queda guardado para validar sin conexión.
//! La validación se repite cada 5 minutos o cuando se pide desde la ventana principal, y el resultado se informa al
//! servidor. La ventana principal lee el resultado desde la opción `abc-cumplimiento`.
use hbb_common::{config::Config, log, sysinfo::System};
use serde_json::{json, Value};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Resultado y políticas vigentes (JSON), visibles para la interfaz.
pub const OPCION: &str = "abc-cumplimiento";
/// La interfaz escribe aquí una marca para pedir una validación inmediata.
pub const OPCION_VALIDAR: &str = "abc-cumplimiento-validar";
const REVALIDAR: Duration = Duration::from_secs(300);

struct Estado {
    ultima: Option<Instant>,
    marca: String,
    ocupado: bool,
}
static ESTADO: Mutex<Estado> = Mutex::new(Estado { ultima: None, marca: String::new(), ocupado: false });

fn base(url_latido: &str) -> String {
    url_latido.trim_end_matches("/api/heartbeat").to_owned()
}

fn so() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn guardado() -> Value {
    serde_json::from_str(&Config::get_option(OPCION)).unwrap_or(Value::Null)
}

/// Llamado con cada respuesta del latido. `version`: versión del listado que informa el servidor.
pub fn en_latido(url_latido: &str, id: &str, version: Option<String>) {
    let actual = guardado();
    let version_local = actual["version"].as_str().unwrap_or("").to_owned();
    let descargar = matches!(&version, Some(v) if *v != version_local);
    let marca = Config::get_option(OPCION_VALIDAR);
    {
        let mut e = ESTADO.lock().unwrap();
        if e.ocupado {
            return;
        }
        let toca = e.ultima.map(|t| t.elapsed() >= REVALIDAR).unwrap_or(true) || marca != e.marca;
        // Sin listado propio ni nuevo: no hay nada que validar.
        if !descargar && (!toca || actual.is_null()) {
            return;
        }
        e.ocupado = true;
        e.marca = marca;
    }
    let (url, id) = (url_latido.to_owned(), id.to_owned());
    std::thread::spawn(move || {
        let mut politicas = actual["politicas"].clone();
        let mut version = version_local;
        if descargar {
            match obtener(&url, &id) {
                Ok((v, p)) => {
                    log::info!("abc: listado de cumplimiento {v} recibido ({} políticas)", p.as_array().map(|x| x.len()).unwrap_or(0));
                    version = v;
                    politicas = p;
                }
                // Sin conexión: se usa el último listado guardado; no se registra el fallo.
                Err(_) => {}
            }
        }
        if politicas.is_array() {
            let r = validar(&version, &politicas);
            Config::set_option(OPCION.to_owned(), r.to_string());
            informar(&url, &id, &r);
        }
        let mut e = ESTADO.lock().unwrap();
        e.ocupado = false;
        e.ultima = Some(Instant::now());
    });
}

fn obtener(url: &str, id: &str) -> Result<(String, Value), String> {
    let cuerpo = json!({ "id": id, "uuid": crate::encode64(hbb_common::get_uuid()), "so": so() });
    let r = crate::post_request_sync(format!("{}/api/abc/cumplimiento", base(url)), cuerpo.to_string(), "").map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&r).map_err(|e| e.to_string())?;
    let version = v["version"].as_str().ok_or("respuesta sin versión")?.to_owned();
    if !v["politicas"].is_array() {
        return Err("respuesta sin políticas".into());
    }
    Ok((version, v["politicas"].clone()))
}

/// Compara las políticas con el inventario y los procesos del equipo.
fn validar(version: &str, politicas: &Value) -> Value {
    let apps = crate::abc_software::inventario();
    let mut sys = System::new();
    sys.refresh_processes();
    let procesos: Vec<String> = sys.processes().values().map(|p| p.name().to_lowercase()).collect();
    let mut resultados = Vec::new();
    let mut cumple = true;
    for p in politicas.as_array().cloned().unwrap_or_default() {
        let patron = p["patron"].as_str().unwrap_or("").trim().to_lowercase();
        let proceso = p["proceso"].as_str().unwrap_or("").trim().to_lowercase();
        let ejecucion = p["requiereEjecucion"].as_bool().unwrap_or(false);
        let obligatoria = p["obligatoria"].as_bool().unwrap_or(true);
        let app = if patron.is_empty() { None } else { apps.iter().find(|a| a.nombre.to_lowercase().contains(&patron)) };
        let corriendo = if !proceso.is_empty() {
            procesos.iter().any(|x| x.contains(&proceso))
        } else {
            app.map(|a| a.ejecutando).unwrap_or(false)
        };
        // Con sólo proceso (sin patrón de aplicación) basta con que esté corriendo.
        let instalada = app.is_some() || (patron.is_empty() && corriendo);
        let (estado, detalle) = if !instalada {
            ("no_instalada", "No está instalada".to_owned())
        } else if ejecucion && !corriendo {
            ("detenida", "Instalada, pero no está en ejecución".to_owned())
        } else {
            ("cumple", match app {
                Some(a) if !a.version.is_empty() => format!("Versión {}", a.version),
                _ => if corriendo { "En ejecución".to_owned() } else { "Instalada".to_owned() },
            })
        };
        if estado != "cumple" && obligatoria {
            cumple = false;
        }
        resultados.push(json!({
            "id": p["id"], "nombre": p["nombre"], "obligatoria": obligatoria, "estado": estado, "detalle": detalle,
        }));
    }
    json!({
        "version": version,
        "politicas": politicas,
        "resultados": resultados,
        "cumple": cumple,
        "validado": chrono::Local::now().format("%d-%m-%Y %H:%M").to_string(),
        "validadoEn": chrono::Utc::now().to_rfc3339(),
    })
}

fn informar(url: &str, id: &str, r: &Value) {
    let cuerpo = json!({
        "id": id, "uuid": crate::encode64(hbb_common::get_uuid()),
        "version": r["version"], "cumple": r["cumple"], "resultados": r["resultados"], "validadoEn": r["validadoEn"],
    });
    // Si falla, se informa en la próxima validación (sin registrar el fallo).
    let _ = crate::post_request_sync(format!("{}/api/abc/cumplimiento/resultado", base(url)), cuerpo.to_string(), "");
}
