//! abcDesk: clave de administración para cerrar el cliente por completo.
//!
//! El servidor central define la clave (Configuración general) y la entrega firmada con la llave de hbbs en la
//! respuesta del latido, sólo cuando cambia su versión. El equipo guarda la sal y el hash (nunca la clave) en la
//! opción `abc-clave-cierre`. Al elegir «Salir» en el ícono de la barra, la ventana pide la clave; si es correcta,
//! se detiene el servicio y se cierran todos los procesos de abcDesk del usuario. Al volver a abrir abcDesk, el
//! servicio se reanuda. Sin clave definida en el servidor se usa la clave de administrador (gateway).
use hbb_common::{
    config::Config,
    log,
    sha2::{Digest, Sha256},
};
use serde_json::Value;
use hbb_common::sodiumoxide::crypto::sign;
use std::sync::{atomic::AtomicBool, Mutex};

pub const OPCION: &str = "abc-clave-cierre";
/// La aplicación se cerró con la clave: al abrirla de nuevo se reanuda el servicio.
pub const OPCION_CERRADO: &str = "abc-cerrado";
/// Ventana abierta desde «Salir» del ícono de la barra: muestra directamente el pedido de clave.
pub static MODO_SALIR: AtomicBool = AtomicBool::new(false);
static FALLOS: Mutex<(u32, Option<std::time::Instant>)> = Mutex::new((0, None));

/// Hash de la clave: SHA-256 iterado (el mismo cálculo que hace el servidor).
pub fn hash(clave: &str, sal: &[u8], iteraciones: u32) -> String {
    let mut h = Sha256::new();
    h.update(sal);
    h.update(clave.as_bytes());
    let mut d = h.finalize().to_vec();
    for _ in 1..iteraciones.max(1) {
        let mut h = Sha256::new();
        h.update(&d);
        h.update(sal);
        d = h.finalize().to_vec();
    }
    hex::encode(d)
}

/// Versión de la clave guardada (se informa en el latido para que el servidor sólo envíe cambios).
pub fn version() -> String {
    serde_json::from_str::<Value>(&Config::get_option(OPCION))
        .ok()
        .and_then(|v| v["version"].as_str().map(|x| x.to_owned()))
        .unwrap_or_default()
}

/// Clave nueva recibida en el latido (proceso del servicio). Se acepta sólo con la firma del servidor.
pub async fn recibir(blob: Value, id: &str) {
    let key = crate::common::get_key(true).await;
    let Some(pk) = crate::decode64(key.trim()).ok().and_then(|b| sign::PublicKey::from_slice(&b)) else {
        return;
    };
    let Some(d) = crate::abc_software::verificar(&blob, &pk) else {
        log::warn!("abc: clave de cierre con firma inválida, ignorada");
        return;
    };
    if d["equipo"].as_str().map(|x| x != id && x != "*").unwrap_or(true) {
        return;
    }
    let ok = d["sal"].as_str().map(|s| !s.is_empty()).unwrap_or(false) && d["hash"].as_str().map(|h| h.len() == 64).unwrap_or(false);
    if ok || d["hash"].as_str() == Some("") {
        Config::set_option(OPCION.to_owned(), d.to_string());
        log::info!("abc: clave de cierre actualizada desde el servidor (versión {})", d["version"].as_str().unwrap_or("?"));
    }
}

/// Verifica la clave en la ventana: «OK», «MAL», «ESPERA» (demasiados intentos) o «SIN_CLAVE» (usar el gateway).
pub fn verificar(clave: &str) -> String {
    {
        let mut f = FALLOS.lock().unwrap();
        if let Some(t) = f.1 {
            if f.0 >= 5 && t.elapsed().as_secs() < 60 {
                return "ESPERA".into();
            }
            if t.elapsed().as_secs() >= 60 {
                *f = (0, None);
            }
        }
    }
    let d: Value = serde_json::from_str(&crate::ui_interface::get_option(OPCION)).unwrap_or(Value::Null);
    let (Some(sal), Some(h)) = (d["sal"].as_str(), d["hash"].as_str()) else { return "SIN_CLAVE".into() };
    if h.is_empty() {
        return "SIN_CLAVE".into();
    }
    let Ok(sal) = hex::decode(sal) else { return "SIN_CLAVE".into() };
    let calc = hash(clave, &sal, d["iteraciones"].as_u64().unwrap_or(100_000) as u32);
    let igual = calc.len() == h.len() && calc.bytes().zip(h.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0;
    if igual {
        *FALLOS.lock().unwrap() = (0, None);
        "OK".into()
    } else {
        let mut f = FALLOS.lock().unwrap();
        *f = (f.0 + 1, Some(std::time::Instant::now()));
        log::warn!("abc: clave de cierre incorrecta");
        "MAL".into()
    }
}

/// Cierra abcDesk por completo: detiene el servicio y termina los demás procesos de abcDesk del usuario.
pub fn salir_completo() {
    log::info!("abc: cierre completo autorizado con la clave de administración");
    // Se guarda la hora de inicio del equipo: al reiniciarlo, abcDesk vuelve a quedar activo (reanudar_tras_reinicio).
    crate::ui_interface::set_option(OPCION_CERRADO.to_owned(), inicio_equipo().to_string());
    crate::ui_interface::set_option("stop-service".to_owned(), "Y".to_owned());
    std::thread::sleep(std::time::Duration::from_millis(800));
    #[cfg(target_os = "macos")]
    if crate::platform::is_installed() {
        // El agente de inicio (KeepAlive) volvería a abrir el servicio y el ícono: se descarga para esta sesión.
        let uid = unsafe { hbb_common::libc::getuid() };
        let _ = std::process::Command::new("launchctl")
            .arg("bootout")
            .arg(format!("gui/{uid}/com.carriez.{}_server", crate::get_app_name()))
            .status();
    }
    let yo = std::process::id();
    let exe = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let mut sys = hbb_common::sysinfo::System::new();
    sys.refresh_processes();
    for (pid, p) in sys.processes() {
        if pid.as_u32() == yo {
            continue;
        }
        let mismo = exe.is_some() && std::fs::canonicalize(p.exe()).ok() == exe;
        if mismo {
            // Sólo se pueden terminar los procesos propios; el servicio de Windows (SYSTEM) queda detenido por opción.
            let _ = p.kill();
        }
    }
    std::process::exit(0);
}

/// Al abrir abcDesk después de un cierre completo, se reanuda el servicio.
pub fn reanudar_si_cerrado() {
    if !crate::ui_interface::get_option(OPCION_CERRADO).is_empty() {
        crate::ui_interface::set_option(OPCION_CERRADO.to_owned(), "".to_owned());
        crate::ui_interface::set_option("stop-service".to_owned(), "".to_owned());
        log::info!("abc: servicio reanudado al abrir abcDesk");
    }
}

/// Hora (segundos Unix) en que se inició el equipo.
fn inicio_equipo() -> u64 {
    hbb_common::sysinfo::System::new().boot_time()
}

/// Al iniciar el servicio: si abcDesk se cerró con la clave antes del último inicio del equipo, vuelve a quedar
/// activo. Así un cierre dura sólo hasta reiniciar y el equipo siempre arranca con abcDesk en marcha. Corre en el
/// proceso dueño de la configuración (`--server` en macOS/Linux, `--service` en Windows), por eso escribe directo.
pub fn reanudar_tras_reinicio() {
    let v = Config::get_option(OPCION_CERRADO);
    if v.is_empty() {
        return;
    }
    // «Y» es el formato anterior (sin hora): se trata como un cierre de un inicio previo.
    let antes = v.parse::<u64>().unwrap_or(0);
    // En Windows la hora de inicio se calcula desde el tiempo encendido y puede moverse unos segundos.
    if inicio_equipo().abs_diff(antes) > 120 {
        Config::set_option(OPCION_CERRADO.to_owned(), "".to_owned());
        Config::set_option("stop-service".to_owned(), "".to_owned());
        log::info!("abc: el equipo se reinició después del cierre con la clave; abcDesk vuelve a quedar activo");
    }
}
