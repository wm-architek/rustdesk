//! Clave de administrador de abcDesk.
//!
//! El control remoto de otros equipos queda oculto en el cliente: aparece al teclear a+b+c+1 y pulsar
//! «Administrador», tras ingresar la clave de administrador. Esa clave vive en AWS Secrets Manager, rota todos los
//! días y se consulta en línea en cada intento a través del gateway de abc (`request-admin-secret`).
//!
//! Configuración (opciones de `RustDesk2.toml`, sección `[options]`; las credenciales también pueden venir de las
//! variables de entorno `ABCDESK_SOPORTE_USUARIO` / `ABCDESK_SOPORTE_CLAVE`):
//!  - `abc-soporte-usuario`, `abc-soporte-clave`: credenciales del gateway (obligatorias, sin valor por defecto);
//!  - `abc-soporte-url`: URL del servicio (por defecto el ambiente dev);
//!  - `abc-soporte-company`, `-country`, `-business`, `-channel`, `-store`, `-terminal`, `-operation`: cabeceras x-*;
//!  - `abc-soporte-store-id`, `abc-soporte-terminal-id`: datos del bloque `header` del cuerpo.
//!
//! Nunca se registran en el log ni la clave ingresada, ni el secreto, ni las credenciales del gateway.

use hbb_common::{config::Config, log, tls::TlsType};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

const URL_POR_DEFECTO: &str = "https://gtwrt-dev.abc.cl/corp/technology/remote-support/device-credentials/device-credential-requests/v1/request-admin-secret";
/// Intentos fallidos seguidos antes de bloquear y duración del bloqueo.
const MAX_FALLOS: u32 = 5;
const BLOQUEO: Duration = Duration::from_secs(5 * 60);
const TIEMPO_ESPERA: Duration = Duration::from_secs(15);
/// Estado «en curso» de la verificación (el mismo convenio que `get_async_job_status`).
const EN_CURSO: &str = " ";

lazy_static::lazy_static! {
    static ref RESULTADO: Mutex<String> = Mutex::new(String::new());
    static ref FALLOS: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));
}

fn opcion(clave: &str, defecto: &str) -> String {
    let v = Config::get_option(clave);
    if v.trim().is_empty() {
        defecto.to_owned()
    } else {
        v.trim().to_owned()
    }
}

fn credencial(opcion_cfg: &str, env: &str) -> String {
    let v = Config::get_option(opcion_cfg);
    if !v.is_empty() {
        return v;
    }
    std::env::var(env).unwrap_or_default()
}

/// IPv4 de la interfaz por la que sale el equipo (la primera no local si no hay ruta por defecto).
fn ip_local() -> String {
    if let Ok(i) = default_net::get_default_interface() {
        if let Some(ip) = i.ipv4.first() {
            return ip.addr.to_string();
        }
    }
    for i in default_net::get_interfaces() {
        for ip in &i.ipv4 {
            if !ip.addr.is_loopback() {
                return ip.addr.to_string();
            }
        }
    }
    "127.0.0.1".to_owned()
}

/// Busca el secreto en la respuesta. Se aceptan los nombres habituales (`secret`, `adminSecret`, `SecretString`…) en
/// cualquier nivel; si el valor es a su vez un JSON (como `SecretString` de Secrets Manager), se busca dentro.
fn extraer_secreto(v: &Value) -> Option<String> {
    const NOMBRES: [&str; 11] = [
        "adminsecret", "admin_secret", "adminpassword", "admin_password", "secret", "secretvalue",
        "secret_value", "secretstring", "password", "clave", "value",
    ];
    match v {
        Value::Object(m) => {
            for nombre in NOMBRES {
                for (k, x) in m {
                    if k.to_lowercase() != nombre {
                        continue;
                    }
                    match x {
                        Value::String(s) if !s.is_empty() => {
                            if let Ok(interno @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                                if let Some(s) = extraer_secreto(&interno) {
                                    return Some(s);
                                }
                            } else {
                                return Some(s.clone());
                            }
                        }
                        Value::Object(_) => {
                            if let Some(s) = extraer_secreto(x) {
                                return Some(s);
                            }
                        }
                        _ => {}
                    }
                }
            }
            m.values().find_map(|x| match x {
                Value::Object(_) | Value::Array(_) => extraer_secreto(x),
                _ => None,
            })
        }
        Value::Array(a) => a.iter().find_map(extraer_secreto),
        _ => None,
    }
}

/// Compara sin filtrar por tiempo cuántos caracteres coinciden.
fn iguales(a: &str, b: &str) -> bool {
    let (x, y) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    x.iter().zip(y.iter()).fold(0u8, |acc, (p, q)| acc | (p ^ q)) == 0
}

/// Pide el secreto vigente al gateway.
fn pedir_secreto() -> Result<String, String> {
    let url = opcion("abc-soporte-url", URL_POR_DEFECTO);
    if !url.starts_with("https://") {
        return Err("La URL del servicio de claves debe usar https.".into());
    }
    let usuario = credencial("abc-soporte-usuario", "ABCDESK_SOPORTE_USUARIO");
    let clave = credencial("abc-soporte-clave", "ABCDESK_SOPORTE_CLAVE");
    if usuario.is_empty() || clave.is_empty() {
        return Err("Falta configurar las credenciales del servicio de claves en este equipo.".into());
    }
    let ahora = chrono::Local::now();
    let ip = ip_local();
    let info = crate::get_sysinfo();
    let hostname = info["hostname"].as_str().unwrap_or_default().to_owned();
    let username = info["username"].as_str().unwrap_or_default().to_owned();
    let cuerpo = json!({
        "header": {
            "channel": "",
            "commerce": "",
            "country": "",
            "date": ahora.format("%Y-%m-%d").to_string(),
            "hour": ahora.format("%H:%M:%S").to_string(),
            "operation": "request-admin-secret",
            "storeId": opcion("abc-soporte-store-id", "S001"),
            "terminalId": opcion("abc-soporte-terminal-id", "T-01"),
        },
        "body": {
            // El ID de abcDesk identifica al equipo que pide la clave.
            "checkValue": Config::get_id(),
            "hostname": hostname,
            "ip": ip,
            "username": username,
        }
    });

    let enviar = |tls: TlsType| {
        crate::hbbs_http::create_http_client(tls, false)
            .post(&url)
            .timeout(TIEMPO_ESPERA)
            .basic_auth(&usuario, Some(&clave))
            .header("x-company", opcion("abc-soporte-company", "abc"))
            .header("x-country", opcion("abc-soporte-country", "CL"))
            .header("x-business", opcion("abc-soporte-business", "RF"))
            .header("x-channel", opcion("abc-soporte-channel", "POS"))
            .header("x-store", opcion("abc-soporte-store", "AD657"))
            .header("x-terminal", opcion("abc-soporte-terminal", "FP003"))
            .header("x-operation", opcion("abc-soporte-operation", "PURCHASE"))
            .header("x-ipaddress", &ip)
            .header("x-date", ahora.format("%d-%m-%Y").to_string())
            .header("x-hour", ahora.format("%H:%M:%S").to_string())
            .header("X-Trace-Id", uuid::Uuid::new_v4().to_string())
            .header("Content-Type", "application/json")
            .body(cuerpo.to_string())
            .send()
    };
    // Certificado siempre verificado: si rustls no confía en la CA, se reintenta con el almacén del sistema.
    let resp = match enviar(TlsType::Rustls) {
        Ok(r) => r,
        Err(e) if e.is_connect() || e.is_request() => enviar(TlsType::NativeTls).map_err(|e| {
            log::warn!("abc-soporte: sin conexión con el servicio de claves: {e}");
            "No se pudo conectar con el servicio de claves.".to_owned()
        })?,
        Err(e) => {
            log::warn!("abc-soporte: sin conexión con el servicio de claves: {e}");
            return Err("No se pudo conectar con el servicio de claves.".into());
        }
    };
    let estado = resp.status();
    if !estado.is_success() {
        log::warn!("abc-soporte: el servicio de claves respondió HTTP {}", estado.as_u16());
        return Err(match estado.as_u16() {
            401 | 403 => "El servicio de claves rechazó las credenciales de este equipo.".into(),
            _ => format!("El servicio de claves respondió con un error (HTTP {}).", estado.as_u16()),
        });
    }
    let texto = resp.text().map_err(|_| "Respuesta ilegible del servicio de claves.".to_owned())?;
    let v: Value = serde_json::from_str(&texto).map_err(|_| {
        log::warn!("abc-soporte: la respuesta del servicio de claves no es JSON");
        "Respuesta inesperada del servicio de claves.".to_owned()
    })?;
    extraer_secreto(&v).ok_or_else(|| {
        log::warn!("abc-soporte: la respuesta del servicio de claves no trae el secreto");
        "La respuesta del servicio de claves no trae la clave.".to_owned()
    })
}

fn verificar(clave_ingresada: String) -> String {
    {
        let mut f = FALLOS.lock().unwrap();
        if let Some(hasta) = f.1 {
            if Instant::now() < hasta {
                let min = (hasta - Instant::now()).as_secs() / 60 + 1;
                return format!("Demasiados intentos fallidos. Espere {min} min.");
            }
            *f = (0, None);
        }
    }
    let secreto = match pedir_secreto() {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut f = FALLOS.lock().unwrap();
    if iguales(clave_ingresada.trim(), secreto.trim()) {
        *f = (0, None);
        log::info!("abc-soporte: modo administrador habilitado");
        "OK".into()
    } else {
        f.0 += 1;
        log::warn!("abc-soporte: clave de administrador incorrecta ({} de {MAX_FALLOS})", f.0);
        if f.0 >= MAX_FALLOS {
            f.1 = Some(Instant::now() + BLOQUEO);
            return format!("Clave incorrecta. Se bloquearon los intentos por {} min.", BLOQUEO.as_secs() / 60);
        }
        "Clave incorrecta.".into()
    }
}

/// Inicia la verificación en segundo plano; el resultado se lee con `resultado()`.
pub fn iniciar_verificacion(clave: String) {
    {
        let mut r = RESULTADO.lock().unwrap();
        if *r == EN_CURSO {
            return;
        }
        *r = EN_CURSO.to_owned();
    }
    std::thread::spawn(move || {
        let res = verificar(clave);
        *RESULTADO.lock().unwrap() = res;
    });
}

/// " " mientras se verifica; luego "OK" o el mensaje de error.
pub fn resultado() -> String {
    RESULTADO.lock().unwrap().clone()
}
