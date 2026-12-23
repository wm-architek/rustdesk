//! abcDesk: inventario de software del equipo y tareas remotas desde el panel del servidor.
//!
//! - Inventario: aplicaciones instaladas, versión y si están en ejecución. Se envía a `/api/abc/inventario` al
//!   iniciar, cada 10 minutos y cuando el panel lo pide (`abc_inventario` en la respuesta del latido).
//! - Tareas: iniciar, detener, reiniciar, desinstalar una aplicación del inventario e instalar un paquete publicado
//!   en el servidor. Llegan en la respuesta del latido (`abc_tareas`) **firmadas con la llave ed25519 del servidor**
//!   (la misma llave que el cliente usa para el servidor de ID); sin firma válida no se ejecuta nada. Cada tarea
//!   trae el ID del equipo, una fecha de vencimiento y un identificador que no se acepta dos veces.
//! - Límites: sólo se actúa sobre aplicaciones que el propio equipo reportó (no se aceptan rutas ni comandos
//!   libres), nunca sobre abcDesk ni sobre aplicaciones del sistema, y los paquetes se descargan sólo desde
//!   `/descargas/` del mismo servidor, verificando su SHA-256.
//!
//! Todo se escribe con `std::process::Command` y ramas `cfg!(…)` en tiempo de ejecución, para que el código de las
//! tres plataformas compile (y se revise) en cualquiera de ellas.

use hbb_common::{config::LocalConfig, log, sodiumoxide::crypto::sign};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

const CADA: Duration = Duration::from_secs(10 * 60);
const OPCION_HECHAS: &str = "abc-tareas-hechas";
const MAX_PAQUETE: u64 = 2 << 30; // 2 GB

lazy_static::lazy_static! {
    static ref ULTIMO_ENVIO: Mutex<Option<Instant>> = Mutex::new(None);
    static ref ENVIANDO: Mutex<bool> = Mutex::new(false);
    static ref EN_CURSO: Mutex<Vec<String>> = Mutex::new(Vec::new());
}

#[derive(Clone, Serialize, Default, Debug)]
pub struct App {
    /// Identificador estable dentro del equipo (ruta del bundle, clave de registro o nombre de paquete).
    pub clave: String,
    pub nombre: String,
    pub version: String,
    pub editor: String,
    pub ruta: String,
    pub ejecutando: bool,
    pub procesos: u32,
    /// Aplicación del sistema o el propio abcDesk: sólo se informa, no admite tareas de desinstalación.
    pub protegida: bool,
    /// Qué tareas admite en este equipo.
    pub acciones: Vec<&'static str>,
    #[serde(skip)]
    ejecutable: String,
    #[serde(skip)]
    desinstalar: String,
}

fn salida(cmd: &mut Command) -> Option<String> {
    let o = cmd.output().ok()?;
    if !o.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).to_string())
}

fn correr(cmd: &mut Command) -> Result<String, String> {
    let o = cmd.output().map_err(|e| format!("no se pudo ejecutar: {e}"))?;
    let texto = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let texto = texto.trim().chars().take(600).collect::<String>();
    if o.status.success() {
        Ok(texto)
    } else {
        Err(if texto.is_empty() { format!("terminó con código {:?}", o.status.code()) } else { texto })
    }
}

/// Comillas simples de PowerShell.
fn ps_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn powershell(script: &str) -> Command {
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]);
    c
}

// ---------------------------------------------------------------- inventario

fn es_propia(nombre: &str, ruta: &str) -> bool {
    let n = nombre.to_lowercase();
    let r = ruta.to_lowercase();
    n.contains("rustdesk") || n.contains("abcdesk") || r.contains("rustdesk") || r.contains("abcdesk")
}

fn procesos_unix() -> Vec<(u32, String)> {
    salida(Command::new("ps").args(["-axo", "pid=,comm="]))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            let (pid, comm) = l.split_once(' ')?;
            Some((pid.trim().parse().ok()?, comm.trim().to_owned()))
        })
        .collect()
}

fn plist(app: &Path) -> Value {
    salida(Command::new("plutil").args(["-convert", "json", "-o", "-"]).arg(app.join("Contents/Info.plist")))
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

fn apps_macos() -> Vec<App> {
    let mut dirs: Vec<(PathBuf, bool)> = vec![
        ("/Applications".into(), false),
        ("/Applications/Utilities".into(), false),
        ("/System/Applications".into(), true),
        ("/System/Applications/Utilities".into(), true),
    ];
    if let Ok(h) = std::env::var("HOME") {
        dirs.push((PathBuf::from(h).join("Applications"), false));
    }
    let procesos = procesos_unix();
    let mut res = Vec::new();
    for (d, sistema) in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("app") {
                continue;
            }
            let info = plist(&p);
            let s = |k: &str| info[k].as_str().unwrap_or_default().to_owned();
            let archivo = p.file_stem().and_then(|x| x.to_str()).unwrap_or_default().to_owned();
            let nombre = [s("CFBundleDisplayName"), s("CFBundleName"), archivo.clone()]
                .into_iter()
                .find(|x| !x.is_empty())
                .unwrap_or_default();
            let ruta = p.to_string_lossy().to_string();
            let prefijo = format!("{}/Contents/MacOS/", ruta);
            let n = procesos.iter().filter(|(_, c)| c.starts_with(&prefijo)).count() as u32;
            let propia = es_propia(&nombre, &ruta);
            let protegida = sistema || propia;
            let mut acciones = vec![];
            if !propia {
                acciones.extend(["iniciar", "detener", "reiniciar"]);
                if !sistema {
                    acciones.push("desinstalar");
                }
            }
            res.push(App {
                clave: ruta.clone(),
                nombre,
                version: [s("CFBundleShortVersionString"), s("CFBundleVersion")].into_iter().find(|x| !x.is_empty()).unwrap_or_default(),
                editor: s("CFBundleIdentifier"),
                ruta,
                ejecutando: n > 0,
                procesos: n,
                protegida,
                acciones,
                ..Default::default()
            });
        }
    }
    res
}

fn apps_windows() -> Vec<App> {
    let regs = r#"$r=@('HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*','HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*');
Get-ItemProperty $r -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -and -not $_.SystemComponent -and -not $_.ParentKeyName } |
Select-Object PSChildName,DisplayName,DisplayVersion,Publisher,InstallLocation,DisplayIcon,UninstallString,QuietUninstallString | ConvertTo-Json -Compress"#;
    let procs = "Get-Process | Where-Object Path | Select-Object Id,Path | ConvertTo-Json -Compress";
    let lista = |s: Option<String>| -> Vec<Value> {
        match s.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            Some(Value::Array(a)) => a,
            Some(v @ Value::Object(_)) => vec![v],
            _ => vec![],
        }
    };
    let regs = lista(salida(&mut powershell(regs)));
    let procs: Vec<String> = lista(salida(&mut powershell(procs)))
        .iter()
        .filter_map(|p| p["Path"].as_str().map(|x| x.to_lowercase()))
        .collect();
    let mut res = Vec::new();
    for r in regs {
        let s = |k: &str| r[k].as_str().unwrap_or_default().trim().to_owned();
        let nombre = s("DisplayName");
        let ubicacion = s("InstallLocation").trim_matches('"').to_owned();
        let icono = s("DisplayIcon").trim_matches('"').to_owned();
        let icono = icono.split(',').next().unwrap_or_default().trim_matches('"').to_owned();
        let ejecutable = if icono.to_lowercase().ends_with(".exe") { icono } else { String::new() };
        let ul = ubicacion.to_lowercase();
        let el = ejecutable.to_lowercase();
        let n = procs
            .iter()
            .filter(|p| (!ul.is_empty() && p.starts_with(ul.trim_end_matches('\\'))) || (!el.is_empty() && **p == el))
            .count() as u32;
        let desinstalar = if !s("QuietUninstallString").is_empty() { s("QuietUninstallString") } else { s("UninstallString") };
        let propia = es_propia(&nombre, &ubicacion);
        let mut acciones = vec![];
        if !propia {
            if !ejecutable.is_empty() {
                acciones.extend(["iniciar", "reiniciar"]);
            }
            if !ul.is_empty() || !el.is_empty() {
                acciones.push("detener");
            }
            if !desinstalar.is_empty() {
                acciones.push("desinstalar");
            }
        }
        res.push(App {
            clave: s("PSChildName"),
            nombre,
            version: s("DisplayVersion"),
            editor: s("Publisher"),
            ruta: if ubicacion.is_empty() { ejecutable.clone() } else { ubicacion },
            ejecutando: n > 0,
            procesos: n,
            protegida: propia,
            acciones,
            ejecutable,
            desinstalar,
        });
    }
    res
}

fn apps_linux() -> Vec<App> {
    let procesos = procesos_unix();
    let filas = salida(Command::new("dpkg-query").args(["-W", "-f=${Package}\t${Version}\t${Maintainer}\n"]))
        .or_else(|| salida(Command::new("rpm").args(["-qa", "--qf", "%{NAME}\t%{VERSION}-%{RELEASE}\t%{VENDOR}\n"])))
        .unwrap_or_default();
    filas
        .lines()
        .filter_map(|l| {
            let mut c = l.split('\t');
            let nombre = c.next()?.trim().to_owned();
            if nombre.is_empty() {
                return None;
            }
            let version = c.next().unwrap_or_default().to_owned();
            let editor = c.next().unwrap_or_default().to_owned();
            let n = procesos.iter().filter(|(_, comm)| Path::new(comm).file_name().and_then(|x| x.to_str()) == Some(&nombre)).count() as u32;
            let propia = es_propia(&nombre, "");
            Some(App {
                clave: nombre.clone(),
                nombre: nombre.clone(),
                version,
                editor,
                ruta: String::new(),
                ejecutando: n > 0,
                procesos: n,
                protegida: propia,
                acciones: if propia { vec![] } else { vec!["iniciar", "detener", "reiniciar", "desinstalar"] },
                ejecutable: nombre,
                ..Default::default()
            })
        })
        .collect()
}

pub fn inventario() -> Vec<App> {
    let mut v = if cfg!(target_os = "macos") {
        apps_macos()
    } else if cfg!(windows) {
        apps_windows()
    } else {
        apps_linux()
    };
    v.sort_by(|a, b| a.nombre.to_lowercase().cmp(&b.nombre.to_lowercase()));
    v.dedup_by(|a, b| a.clave == b.clave);
    v
}

/// Base `http(s)://host:puerto` del servidor, a partir de la URL del latido.
fn base(url_latido: &str) -> String {
    url_latido.trim_end_matches("/api/heartbeat").to_owned()
}

fn enviar_inventario(url_latido: String, id: String) {
    {
        let mut e = ENVIANDO.lock().unwrap();
        if *e {
            return;
        }
        *e = true;
    }
    *ULTIMO_ENVIO.lock().unwrap() = Some(Instant::now());
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let apps = inventario();
        let cuerpo = json!({
            "id": id,
            "uuid": crate::encode64(hbb_common::get_uuid()),
            "so": if cfg!(target_os = "macos") { "macos" } else if cfg!(windows) { "windows" } else { "linux" },
            "apps": apps,
        });
        match crate::post_request_sync(format!("{}/api/abc/inventario", base(&url_latido)), cuerpo.to_string(), "") {
            Ok(_) => log::info!("abc: inventario enviado ({} aplicaciones, {} ms)", apps.len(), t0.elapsed().as_millis()),
            // Sin conexión con el servidor: se reintenta en el próximo ciclo, sin registrar el fallo.
            Err(_) => {}
        }
        *ENVIANDO.lock().unwrap() = false;
    });
}

/// Llamado en cada vuelta del latido: envía el inventario la primera vez y luego cada 10 minutos.
pub fn quizas_enviar_inventario(url_latido: &str, id: &str) {
    let toca = ULTIMO_ENVIO.lock().unwrap().map(|t| t.elapsed() >= CADA).unwrap_or(true);
    if toca {
        enviar_inventario(url_latido.to_owned(), id.to_owned());
    }
}

/// El panel pidió un inventario actualizado.
pub fn pedir_inventario(url_latido: &str, id: &str) {
    enviar_inventario(url_latido.to_owned(), id.to_owned());
}

// ---------------------------------------------------------------- tareas firmadas

fn ya_hecha(id: &str) -> bool {
    LocalConfig::get_option(OPCION_HECHAS).split(',').any(|x| x == id) || EN_CURSO.lock().unwrap().iter().any(|x| x == id)
}

fn marcar_hecha(id: &str) {
    let mut v: Vec<String> = LocalConfig::get_option(OPCION_HECHAS).split(',').filter(|x| !x.is_empty()).map(|x| x.to_owned()).collect();
    v.push(id.to_owned());
    let n = v.len();
    if n > 200 {
        v.drain(0..n - 200);
    }
    LocalConfig::set_option(OPCION_HECHAS.to_owned(), v.join(","));
}

/// Verifica la firma de una tarea con la llave del servidor y devuelve sus datos.
pub(crate) fn verificar(t: &Value, pk: &sign::PublicKey) -> Option<Value> {
    let datos = t["datos"].as_str()?;
    let firma = crate::decode64(t["firma"].as_str()?).ok()?;
    let firma: [u8; 64] = firma.as_slice().try_into().ok()?;
    let sig = sign::Signature::new(firma);
    if !sign::verify_detached(&sig, datos.as_bytes(), pk) {
        return None;
    }
    serde_json::from_str(datos).ok()
}

/// Tareas recibidas en la respuesta del latido. Las válidas se ejecutan en segundo plano.
pub async fn recibir_tareas(url_latido: &str, id: &str, tareas: Value) {
    let Value::Array(tareas) = tareas else { return };
    let key = crate::common::get_key(true).await;
    let Some(pk) = crate::decode64(key.trim()).ok().and_then(|b| sign::PublicKey::from_slice(&b)) else {
        log::warn!("abc: sin llave del servidor; se ignoran las tareas");
        return;
    };
    for t in tareas.iter().take(10) {
        let Some(d) = verificar(t, &pk) else {
            log::warn!("abc: tarea con firma inválida, ignorada");
            continue;
        };
        let tid = d["id"].as_str().unwrap_or_default().to_owned();
        if tid.is_empty() || tid.len() > 64 || d["equipo"].as_str() != Some(id) {
            log::warn!("abc: tarea para otro equipo o sin identificador, ignorada");
            continue;
        }
        if d["vence"].as_i64().unwrap_or(0) < hbb_common::get_time() {
            log::warn!("abc: tarea {tid} vencida, ignorada");
            continue;
        }
        if ya_hecha(&tid) {
            continue;
        }
        EN_CURSO.lock().unwrap().push(tid.clone());
        let (url, id) = (url_latido.to_owned(), id.to_owned());
        std::thread::spawn(move || {
            if d["accion"].as_str() != Some("aviso") {
                log::info!("abc: tarea {tid}: {} {}", d["accion"].as_str().unwrap_or("?"), d["app"]["nombre"].as_str().or(d["paquete"]["archivo"].as_str()).unwrap_or(""));
            }
            let r = ejecutar(&url, &d);
            marcar_hecha(&tid);
            EN_CURSO.lock().unwrap().retain(|x| x != &tid);
            let (ok, detalle) = match r {
                Ok(s) => (true, s),
                Err(s) => (false, s),
            };
            if !ok {
                log::warn!("abc: tarea {tid} falló: {detalle}");
            }
            let cuerpo = json!({ "id": id, "uuid": crate::encode64(hbb_common::get_uuid()), "tarea": tid, "ok": ok, "detalle": detalle });
            // Si el servidor no responde, el panel reenvía la tarea y el equipo vuelve a informar (sin registrar el fallo).
            let _ = crate::post_request_sync(format!("{}/api/abc/tarea", base(&url)), cuerpo.to_string(), "");
            if !matches!(d["accion"].as_str(), Some("aviso") | Some("escritorio") | Some("diagnostico") | Some("mac_fija") | Some("listar_archivos") | Some("listar_logs") | Some("enviar_archivos")) {
                std::thread::sleep(Duration::from_secs(2));
                enviar_inventario(url, id);
            }
        });
    }
}

fn ejecutar(url_latido: &str, d: &Value) -> Result<String, String> {
    let accion = d["accion"].as_str().unwrap_or_default();
    if accion == "diagnostico" {
        return crate::abc_diagnostico::ejecutar(url_latido, d, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "instalar" {
        return instalar(url_latido, &d["paquete"], d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "escritorio" {
        return crate::abc_escritorio::iniciar(url_latido, d, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "listar_archivos" {
        return crate::abc_archivos::listar(url_latido, d, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "listar_logs" {
        return crate::abc_archivos::listar_logs(url_latido, d, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "enviar_archivos" {
        return crate::abc_archivos::enviar(url_latido, d, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "mac_fija" {
        return crate::abc_perifericos::fijar_mac(url_latido, d["equipo"].as_str().unwrap_or_default());
    }
    if accion == "aviso" {
        // El servidor informa quién (usuario del panel) se conecta de forma remota a este equipo.
        let s = &d["soporte"];
        log::info!(
            "abc: conexión remota de soporte: {} <{}> desde el panel ({})",
            s["nombre"].as_str().unwrap_or("?"),
            s["email"].as_str().unwrap_or("?"),
            s["via"].as_str().unwrap_or("abcDesk"),
        );
        return Ok("Aviso registrado en el equipo.".into());
    }
    let clave = d["app"]["clave"].as_str().unwrap_or_default();
    // La aplicación debe estar en el inventario actual del propio equipo.
    let app = inventario().into_iter().find(|a| a.clave == clave).ok_or("La aplicación ya no está instalada en el equipo.")?;
    if !app.acciones.contains(&accion) {
        return Err(format!("La acción «{accion}» no está permitida para {}.", app.nombre));
    }
    match accion {
        "iniciar" => iniciar(&app),
        "detener" => detener(&app),
        "reiniciar" => {
            let _ = detener(&app);
            std::thread::sleep(Duration::from_secs(2));
            iniciar(&app)
        }
        "desinstalar" => desinstalar(&app),
        _ => Err(format!("Acción desconocida: {accion}")),
    }
}

fn iniciar(app: &App) -> Result<String, String> {
    if cfg!(target_os = "macos") {
        correr(Command::new("open").arg("-a").arg(&app.ruta)).map(|_| format!("{} iniciada.", app.nombre))
    } else if cfg!(windows) {
        correr(&mut powershell(&format!("Start-Process -FilePath {}", ps_q(&app.ejecutable)))).map(|_| format!("{} iniciada.", app.nombre))
    } else {
        Command::new(&app.ejecutable).spawn().map(|_| format!("{} iniciada.", app.nombre)).map_err(|e| e.to_string())
    }
}

fn detener(app: &App) -> Result<String, String> {
    if cfg!(target_os = "macos") || !cfg!(windows) {
        let pids: Vec<u32> = if cfg!(target_os = "macos") {
            let prefijo = format!("{}/Contents/MacOS/", app.ruta);
            procesos_unix().into_iter().filter(|(_, c)| c.starts_with(&prefijo)).map(|(p, _)| p).collect()
        } else {
            procesos_unix().into_iter().filter(|(_, c)| Path::new(c).file_name().and_then(|x| x.to_str()) == Some(app.ejecutable.as_str())).map(|(p, _)| p).collect()
        };
        if pids.is_empty() {
            return Ok(format!("{} no estaba en ejecución.", app.nombre));
        }
        for p in &pids {
            let _ = Command::new("kill").arg("-TERM").arg(p.to_string()).status();
        }
        // Se espera el cierre ordenado; lo que siga vivo a los 10 s se fuerza.
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(500));
            let vivos = procesos_unix();
            if !pids.iter().any(|p| vivos.iter().any(|(v, _)| v == p)) {
                return Ok(format!("{} detenida.", app.nombre));
            }
        }
        for p in &pids {
            let _ = Command::new("kill").arg("-KILL").arg(p.to_string()).status();
        }
        Ok(format!("{} detenida (forzado).", app.nombre))
    } else {
        let filtro = if !app.ejecutable.is_empty() {
            format!("$_.Path -eq {}", ps_q(&app.ejecutable))
        } else {
            format!("$_.Path -like {}", ps_q(&format!("{}*", app.ruta.trim_end_matches('\\'))))
        };
        correr(&mut powershell(&format!("Get-Process | Where-Object {{ $_.Path -and ({filtro}) }} | Stop-Process -Force"))).map(|_| format!("{} detenida.", app.nombre))
    }
}

fn desinstalar(app: &App) -> Result<String, String> {
    if app.protegida {
        return Err("Aplicación protegida: no se desinstala de forma remota.".into());
    }
    let _ = detener(app);
    if cfg!(target_os = "macos") {
        // Se mueve a la papelera del usuario: es recuperable.
        let home = std::env::var("HOME").map_err(|_| "sin carpeta de usuario")?;
        let nombre = Path::new(&app.ruta).file_name().and_then(|x| x.to_str()).unwrap_or("app.app").to_owned();
        let mut destino = PathBuf::from(&home).join(".Trash").join(&nombre);
        if destino.exists() {
            destino = PathBuf::from(&home).join(".Trash").join(format!("{} {}", hbb_common::get_time(), nombre));
        }
        correr(Command::new("mv").arg(&app.ruta).arg(&destino)).map(|_| format!("{} desinstalada (movida a la papelera).", app.nombre))
    } else if cfg!(windows) {
        let mut cmd = app.desinstalar.clone();
        let l = cmd.to_lowercase();
        if l.contains("msiexec") {
            cmd = cmd.replace("/I", "/X").replace("/i", "/X");
            if !l.contains("/qn") && !l.contains("/quiet") {
                cmd.push_str(" /qn /norestart");
            }
        }
        correr(Command::new("cmd").args(["/C", &cmd])).map(|_| format!("{} desinstalada.", app.nombre))
    } else if salida(Command::new("which").arg("dpkg")).is_some() {
        correr(Command::new("dpkg").args(["-r", &app.clave])).map(|_| format!("{} desinstalada.", app.nombre))
    } else {
        correr(Command::new("rpm").args(["-e", &app.clave])).map(|_| format!("{} desinstalada.", app.nombre))
    }
}

/// Descarga un paquete del servidor (`/descargas/<archivo>` o `/api/abc/repositorio/<archivo>`), verifica su
/// SHA-256 e instala.
fn instalar(url_latido: &str, p: &Value, id: &str) -> Result<String, String> {
    let archivo = p["archivo"].as_str().unwrap_or_default();
    let sha = p["sha256"].as_str().unwrap_or_default().to_lowercase();
    let argumentos = p["argumentos"].as_str().unwrap_or_default();
    if archivo.is_empty() || !archivo.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) || archivo.starts_with('.') {
        return Err("Nombre de paquete no válido.".into());
    }
    if sha.len() != 64 {
        return Err("La tarea no trae el SHA-256 del paquete.".into());
    }
    let dir = std::env::temp_dir().join(format!("abcdesk-paquete-{}", hbb_common::get_time()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let local = dir.join(archivo);
    // Origen «repositorio»: paquetes de instalación remota, sólo para el equipo con la tarea (cabeceras id/uuid).
    // Origen «descargas» (o sin origen, tareas antiguas): instaladores públicos de /descargas.
    let repositorio = p["origen"].as_str() == Some("repositorio");
    let url = if repositorio {
        format!("{}/api/abc/repositorio/{}", base(url_latido), archivo)
    } else {
        format!("{}/descargas/{}", base(url_latido), archivo)
    };
    let r = (|| {
        let mut req = crate::hbbs_http::create_http_client(hbb_common::tls::TlsType::Rustls, false)
            .get(&url)
            .timeout(Duration::from_secs(30 * 60));
        if repositorio {
            req = req.header("x-abc-id", id).header("x-abc-uuid", crate::encode64(hbb_common::get_uuid()));
        }
        let mut resp = req
            .send()
            .map_err(|e| format!("no se pudo descargar el paquete: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("el servidor respondió HTTP {} al descargar el paquete", resp.status().as_u16()));
        }
        let mut f = std::fs::File::create(&local).map_err(|e| e.to_string())?;
        let n = std::io::copy(&mut (&mut resp).take(MAX_PAQUETE), &mut f).map_err(|e| e.to_string())?;
        drop(f);
        let mut h = Sha256::new();
        let mut f = std::fs::File::open(&local).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, &mut h).map_err(|e| e.to_string())?;
        let real = hex::encode(h.finalize());
        if real != sha {
            return Err("El SHA-256 del paquete descargado no coincide: no se instaló.".into());
        }
        log::info!("abc: paquete {archivo} descargado ({n} bytes) y verificado");
        instalar_archivo(&local, &dir, argumentos)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    r
}

use std::io::Read;

fn instalar_archivo(f: &Path, dir: &Path, argumentos: &str) -> Result<String, String> {
    let ext = f.to_string_lossy().to_lowercase();
    if cfg!(target_os = "macos") {
        if ext.ends_with(".dmg") {
            let mnt = dir.join("montaje");
            std::fs::create_dir_all(&mnt).map_err(|e| e.to_string())?;
            correr(Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"]).arg(&mnt).arg(f))?;
            let r = copiar_app(&mnt);
            let _ = Command::new("hdiutil").args(["detach", "-force"]).arg(&mnt).status();
            r
        } else if ext.ends_with(".zip") {
            let x = dir.join("zip");
            correr(Command::new("ditto").args(["-x", "-k"]).arg(f).arg(&x))?;
            copiar_app(&x)
        } else if ext.ends_with(".pkg") {
            correr(Command::new("installer").args(["-pkg"]).arg(f).args(["-target", "/"]))
                .map(|_| "Paquete instalado.".to_owned())
                .map_err(|e| format!("installer: {e} (los .pkg requieren que abcDesk corra como administrador)"))
        } else {
            Err("Formato no soportado en macOS (use .dmg, .zip o .pkg).".into())
        }
    } else if cfg!(windows) {
        if ext.ends_with(".msi") {
            let extra = if argumentos.is_empty() { "/qn /norestart" } else { argumentos };
            correr(Command::new("cmd").args(["/C", &format!("msiexec /i \"{}\" {extra}", f.display())])).map(|_| "Paquete instalado.".to_owned())
        } else if ext.ends_with(".exe") {
            let args = if argumentos.is_empty() { "/S" } else { argumentos };
            correr(&mut powershell(&format!("$p = Start-Process -FilePath {} -ArgumentList {} -Wait -PassThru; exit $p.ExitCode", ps_q(&f.to_string_lossy()), ps_q(args))))
                .map(|_| "Paquete instalado.".to_owned())
        } else {
            Err("Formato no soportado en Windows (use .msi o .exe).".into())
        }
    } else if ext.ends_with(".deb") {
        correr(Command::new("dpkg").arg("-i").arg(f)).map(|_| "Paquete instalado.".to_owned())
    } else if ext.ends_with(".rpm") {
        correr(Command::new("rpm").arg("-Uvh").arg(f)).map(|_| "Paquete instalado.".to_owned())
    } else {
        Err("Formato no soportado en Linux (use .deb o .rpm).".into())
    }
}

/// Copia a /Applications la primera aplicación (.app) que haya en `origen`. Si ya existía, la anterior va a la
/// papelera del usuario.
fn copiar_app(origen: &Path) -> Result<String, String> {
    let app = std::fs::read_dir(origen)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("app") && !p.is_symlink())
        .ok_or("El paquete no contiene una aplicación (.app).")?;
    let nombre = app.file_name().unwrap_or_default().to_owned();
    if es_propia(&nombre.to_string_lossy(), "") {
        return Err("abcDesk no se actualiza con esta tarea.".into());
    }
    let destino = Path::new("/Applications").join(&nombre);
    if destino.exists() {
        if let Ok(home) = std::env::var("HOME") {
            let papelera = PathBuf::from(home).join(".Trash").join(format!("{} {}", hbb_common::get_time(), nombre.to_string_lossy()));
            correr(Command::new("mv").arg(&destino).arg(&papelera))?;
        }
    }
    correr(Command::new("ditto").arg(&app).arg(&destino))?;
    Ok(format!("{} instalada en /Applications.", nombre.to_string_lossy().trim_end_matches(".app")))
}
