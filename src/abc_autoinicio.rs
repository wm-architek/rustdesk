//! abcDesk (macOS): inicio automático al iniciar sesión.
//!
//! Instalado en /Applications, abcDesk registra un agente de launchd del usuario
//! (`~/Library/LaunchAgents/com.carriez.abcDesk_server.plist`) que abre el servicio y el ícono de la barra
//! (`--server`) al iniciar sesión y lo vuelve a abrir si se cae. No pide contraseña de administrador. Si ya está
//! instalado el servicio del sistema (botón «Instalar» de la ventana, `/Library/LaunchAgents`), ése manda y el
//! agente del usuario se quita para no abrir dos servicios.
use hbb_common::log;
use std::path::PathBuf;

/// Identificador del paquete de abcDesk en macOS (Info.plist).
pub const ID_PAQUETE: &str = "com.architek.desk";

fn etiqueta() -> String {
    format!("{}_server", crate::get_full_name())
}

fn agente_usuario() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{}.plist", etiqueta())))
}

fn agente_sistema() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchAgents/{}.plist", etiqueta()))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn plist(exe: &str, dir: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>
  <key>AssociatedBundleIdentifiers</key><string>{}</string>
  <key>LimitLoadToSessionType</key><array><string>Aqua</string></array>
  <key>ProgramArguments</key><array><string>{}</string><string>--server</string></array>
  <key>WorkingDirectory</key><string>{}</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
        esc(&etiqueta()),
        esc(&crate::platform::get_bundle_id().unwrap_or_else(|| ID_PAQUETE.to_owned())),
        esc(exe),
        esc(dir)
    )
}

fn launchctl(args: &[&str]) -> bool {
    std::process::Command::new("launchctl")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// ¿Queda configurado el inicio automático (agente del usuario o del sistema)?
pub fn configurado() -> bool {
    agente_sistema().exists() || agente_usuario().map(|p| p.exists()).unwrap_or(false)
}

/// Deja configurado el inicio automático. Devuelve `true` si launchd acaba de abrir el servicio (`--server`), en
/// cuyo caso no hay que abrirlo a mano.
pub fn asegurar() -> bool {
    let Some(ruta) = agente_usuario() else { return false };
    if agente_sistema().exists() {
        // El servicio del sistema ya inicia abcDesk: se quita el agente del usuario si quedó de antes.
        if ruta.exists() {
            let uid = unsafe { hbb_common::libc::getuid() };
            launchctl(&["bootout", &format!("gui/{uid}"), &ruta.to_string_lossy()]);
            let _ = std::fs::remove_file(&ruta);
            log::info!("abc: agente de inicio del usuario reemplazado por el del sistema");
        }
        return false;
    }
    // Sólo desde la aplicación instalada: abierta desde el .dmg o la carpeta de descargas no se registra.
    if !crate::platform::is_installed() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let exe = exe.to_string_lossy().to_string();
    let dir = std::path::Path::new(&exe).parent().map(|p| format!("{}/", p.to_string_lossy())).unwrap_or_default();
    let cuerpo = plist(&exe, &dir);
    if std::fs::read_to_string(&ruta).ok().as_deref() != Some(cuerpo.as_str()) {
        if let Some(d) = ruta.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = ruta.with_extension("plist.tmp");
        if let Err(e) = std::fs::write(&tmp, &cuerpo).and_then(|_| std::fs::rename(&tmp, &ruta)) {
            log::error!("abc: no se pudo registrar el inicio automático: {e}");
            return false;
        }
        log::info!("abc: inicio automático registrado en {}", ruta.display());
    }
    if crate::check_process("--server", false) {
        return false;
    }
    let uid = unsafe { hbb_common::libc::getuid() };
    let dominio = format!("gui/{uid}");
    // Si ya estaba cargado (por ejemplo, se cerró con la clave), bootstrap falla y se vuelve a arrancar.
    let ok = launchctl(&["bootstrap", &dominio, &ruta.to_string_lossy()])
        || launchctl(&["kickstart", &format!("{dominio}/{}", etiqueta())]);
    if ok {
        log::info!("abc: servicio abierto por launchd");
    }
    ok
}
