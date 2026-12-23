//! abcDesk: datos del dispositivo para la ventana principal (hostname, usuario, red, VPN, batería, memoria y CPU).
//!
//! Un hilo en segundo plano recoge los datos cada 5 minutos. La interfaz sólo lee la última muestra
//! (`datos_json`), sin bloquear.
use hbb_common::sysinfo::System;
use serde_json::{json, Value};
use std::{
    process::Command,
    sync::{Mutex, Once},
    time::Duration,
};

const CADA: Duration = Duration::from_secs(300);

static INICIO: Once = Once::new();
static ULTIMO: Mutex<Option<Value>> = Mutex::new(None);

/// Arranca el hilo (una sola vez) y devuelve la última muestra en JSON (`{}` mientras se toma la primera).
pub fn datos_json() -> String {
    INICIO.call_once(|| {
        std::thread::spawn(|| {
            let mut sys = System::new();
            loop {
                let mut d = recoger(&mut sys);
                let espera = CADA;
                d["siguienteSeg"] = json!(espera.as_secs());
                *ULTIMO.lock().unwrap() = Some(d);
                std::thread::sleep(espera);
            }
        });
    });
    ULTIMO.lock().unwrap().as_ref().map(|v| v.to_string()).unwrap_or_else(|| "{}".to_owned())
}

fn comando(programa: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new(programa);
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: sin ventanas de consola cada minuto
    }
    let o = c.output().ok()?;
    if !o.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).to_string())
}

fn redondear(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Número con un solo decimal y coma decimal (es-CL): 83.04 → «83,0».
pub fn un_decimal(x: f64) -> String {
    format!("{:.1}", x).replace('.', ",")
}

// ---------------------------------------------------------------- dominio

static DOMINIO: Mutex<Option<(std::time::Instant, Value)>> = Mutex::new(None);

/// Dominio del equipo (Active Directory si está unido; si no, el dominio DNS). Cambia muy poco: se consulta cada hora.
fn dominio() -> Value {
    if let Some((t, v)) = DOMINIO.lock().unwrap().as_ref() {
        if t.elapsed() < Duration::from_secs(3600) {
            return v.clone();
        }
    }
    let v = consultar_dominio();
    *DOMINIO.lock().unwrap() = Some((std::time::Instant::now(), v.clone()));
    v
}

fn consultar_dominio() -> Value {
    #[cfg(target_os = "macos")]
    {
        if let Some(s) = comando("dsconfigad", &["-show"]) {
            for l in s.lines() {
                if let Some((k, v)) = l.split_once('=') {
                    if k.trim() == "Active Directory Domain" && !v.trim().is_empty() {
                        return json!({ "nombre": v.trim(), "tipo": "Active Directory" });
                    }
                }
            }
        }
        if let Some(s) = comando("scutil", &["--dns"]) {
            if let Some(v) = s.lines().find_map(|l| l.trim().strip_prefix("search domain[0] :").map(|x| x.trim().to_owned())) {
                return json!({ "nombre": v, "tipo": "DNS" });
            }
        }
        return json!({ "nombre": null, "tipo": "Sin dominio" });
    }
    #[cfg(windows)]
    {
        let s = comando(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "$c = Get-CimInstance Win32_ComputerSystem; \"$($c.PartOfDomain)|$($c.Domain)\""],
        )
        .unwrap_or_default();
        let (unido, nombre) = s.trim().split_once('|').unwrap_or(("False", ""));
        if unido.eq_ignore_ascii_case("true") {
            return json!({ "nombre": nombre, "tipo": "Active Directory" });
        }
        return json!({ "nombre": if nombre.is_empty() { Value::Null } else { json!(nombre) }, "tipo": "Grupo de trabajo" });
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(s) = comando("realm", &["list", "--name-only"]) {
            if let Some(v) = s.lines().map(|x| x.trim()).find(|x| !x.is_empty()) {
                return json!({ "nombre": v, "tipo": "Active Directory" });
            }
        }
        if let Some(s) = comando("hostname", &["-d"]) {
            let s = s.trim();
            if !s.is_empty() {
                return json!({ "nombre": s, "tipo": "DNS" });
            }
        }
        if let Ok(s) = std::fs::read_to_string("/etc/resolv.conf") {
            if let Some(v) = s.lines().find_map(|l| l.strip_prefix("search ").or_else(|| l.strip_prefix("domain ")).and_then(|x| x.split_whitespace().next()).map(|x| x.to_owned())) {
                return json!({ "nombre": v, "tipo": "DNS" });
            }
        }
        return json!({ "nombre": null, "tipo": "Sin dominio" });
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    json!({ "nombre": null, "tipo": "Sin dominio" })
}

fn recoger(sys: &mut System) -> Value {
    sys.refresh_memory();
    sys.refresh_cpu();
    std::thread::sleep(hbb_common::sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(500)));
    sys.refresh_cpu();
    let cpu = sys.global_cpu_info().cpu_usage() as f64;
    let total = sys.total_memory() as f64;
    let usada = sys.used_memory() as f64;
    let gib = |b: f64| redondear(b / 1024.0 / 1024.0 / 1024.0);
    let mem = if total > 0.0 { usada / total * 100.0 } else { 0.0 };

    let red = red();
    let mut bat = bateria();
    if let Some(n) = bat["nivel"].as_f64() {
        bat["nivelTxt"] = json!(un_decimal(n));
    }
    json!({
        "hostname": crate::common::hostname(),
        "dominio": dominio(),
        "mac": crate::abc_perifericos::info_mac(),
        "usuario": crate::platform::get_active_username(),
        "red": red,
        "ipPublica": ip_publica(),
        "vpn": vpn(),
        "bateria": bat,
        "memoria": { "uso": redondear(mem), "usoTxt": un_decimal(mem), "usadaGb": un_decimal(gib(usada)), "totalGb": un_decimal(gib(total)) },
        "cpu": { "uso": redondear(cpu), "usoTxt": un_decimal(cpu), "nucleos": sys.cpus().len() },
        "hora": chrono::Local::now().format("%H:%M:%S").to_string(),
    })
}

// ---------------------------------------------------------------- red

fn red() -> Value {
    let i = match default_net::get_default_interface() {
        Ok(i) => i,
        Err(_) => return json!({ "conectado": false, "estado": "Sin conexión de red" }),
    };
    let ip = i.ipv4.first().map(|x| x.addr.to_string()).unwrap_or_default();
    let mac = i.mac_addr.as_ref().map(|m| m.address()).unwrap_or_default();
    let conectado = i.is_up() && !ip.is_empty();
    let (adaptador, wifi) = adaptador(&i);
    let ssid = if wifi { nombre_wifi(&i.name) } else { None };
    let estado = match (conectado, wifi) {
        (false, _) => "Sin conexión de red".to_owned(),
        (true, true) => "Conectado por Wi-Fi".to_owned(),
        (true, false) => "Conectado por cable".to_owned(),
    };
    json!({
        "conectado": conectado,
        "estado": estado,
        "ip": ip,
        "mac": mac.to_uppercase(),
        "interfaz": i.name,
        "adaptador": adaptador,
        "wifi": wifi,
        "ssid": ssid,
        "puertaEnlace": i.gateway.as_ref().map(|g| g.ip_addr.to_string()),
    })
}

/// IP pública con que el equipo sale a internet. Primero la que ve el servidor abcDesk; si el servidor está en la
/// misma red (ve una dirección privada), se consulta a api.ipify.org. `null` si no hay conexión.
fn ip_publica() -> Value {
    let api = crate::ui_interface::get_api_server();
    if !api.is_empty() {
        if let Ok(s) = crate::post_request_sync(format!("{api}/api/abc/mi-ip"), "{}".to_owned(), "") {
            if let Ok(v) = serde_json::from_str::<Value>(&s) {
                if v["publica"].as_bool() == Some(true) {
                    if let Some(ip) = v["ip"].as_str().filter(|x| x.parse::<std::net::IpAddr>().is_ok()) {
                        return json!(ip);
                    }
                }
            }
        }
    }
    let r = crate::http_request_sync("https://api.ipify.org?format=json".to_owned(), "GET".to_owned(), None, "{}".to_owned()).ok();
    let cuerpo = r.and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v["body"].as_str().map(|x| x.to_owned()));
    cuerpo
        .and_then(|b| serde_json::from_str::<Value>(&b).ok())
        .and_then(|v| v["ip"].as_str().filter(|x| x.parse::<std::net::IpAddr>().is_ok()).map(|x| json!(x)))
        .unwrap_or(Value::Null)
}

/// Tipo de equipo para el panel: «servidor» (Windows Server y similares), «notebook» (tiene batería) o «escritorio».
pub fn tipo_equipo() -> &'static str {
    let os = hbb_common::sysinfo::System::new().long_os_version().unwrap_or_default().to_lowercase();
    if os.contains("server") {
        return "servidor";
    }
    if bateria()["presente"].as_bool() == Some(true) { "notebook" } else { "escritorio" }
}

/// Nombre legible del adaptador y si es inalámbrico.
fn adaptador(i: &default_net::Interface) -> (String, bool) {
    #[cfg(target_os = "macos")]
    {
        // networksetup: «Hardware Port: Wi-Fi» / «Device: en0»
        if let Some(s) = comando("networksetup", &["-listallhardwareports"]) {
            let mut puerto = String::new();
            for l in s.lines() {
                if let Some(p) = l.strip_prefix("Hardware Port: ") {
                    puerto = p.trim().to_owned();
                } else if let Some(d) = l.strip_prefix("Device: ") {
                    if d.trim() == i.name {
                        let wifi = puerto.eq_ignore_ascii_case("Wi-Fi") || puerto.contains("AirPort");
                        return (puerto, wifi);
                    }
                }
            }
        }
        return (i.name.clone(), false);
    }
    #[cfg(windows)]
    {
        let wifi = i.if_type == default_net::interface::InterfaceType::Wireless80211;
        let nombre = match (&i.friendly_name, &i.description) {
            (Some(f), Some(d)) if !d.is_empty() => format!("{f} ({d})"),
            (Some(f), _) => f.clone(),
            (None, Some(d)) => d.clone(),
            _ => i.name.clone(),
        };
        return (nombre, wifi);
    }
    #[cfg(target_os = "linux")]
    {
        let wifi = std::path::Path::new(&format!("/sys/class/net/{}/wireless", i.name)).exists()
            || i.if_type == default_net::interface::InterfaceType::Wireless80211;
        return (i.name.clone(), wifi);
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    (i.name.clone(), false)
}

fn nombre_wifi(_interfaz: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // Desde macOS 14 el SSID aparece como <redacted> si la app no tiene permiso de ubicación.
        let s = comando("ipconfig", &["getsummary", _interfaz])?;
        for l in s.lines() {
            let l = l.trim();
            if let Some(v) = l.strip_prefix("SSID : ") {
                let v = v.trim();
                return Some(if v == "<redacted>" { "(oculto por macOS)".to_owned() } else { v.to_owned() });
            }
        }
        if let Some(s) = comando("networksetup", &["-getairportnetwork", _interfaz]) {
            if let Some((_, v)) = s.split_once(": ") {
                return Some(v.trim().to_owned());
            }
        }
        return None;
    }
    #[cfg(windows)]
    {
        // netsh: «    SSID                   : MiRed» (no «BSSID»); funciona en cualquier idioma.
        let s = comando("netsh", &["wlan", "show", "interfaces"])?;
        for l in s.lines() {
            if let Some((k, v)) = l.split_once(':') {
                if k.trim().eq_ignore_ascii_case("SSID") {
                    let v = v.trim();
                    if !v.is_empty() {
                        return Some(v.to_owned());
                    }
                }
            }
        }
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(s) = comando("iwgetid", &["-r"]) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_owned());
            }
        }
        let s = comando("nmcli", &["-t", "-f", "active,ssid", "dev", "wifi"])?;
        return s.lines().find_map(|l| l.strip_prefix("yes:").or_else(|| l.strip_prefix("sí:")).map(|x| x.to_owned()));
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    None
}

// ---------------------------------------------------------------- VPN

/// IPv4 utilizable (ni local de enlace ni loopback).
fn ipv4_util(i: &default_net::Interface) -> Option<String> {
    i.ipv4
        .iter()
        .find(|x| !x.addr.is_loopback() && !x.addr.is_link_local())
        .map(|x| x.addr.to_string())
}

fn vpn() -> Value {
    let mut nombres: Vec<String> = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(s) = comando("scutil", &["--nc", "list"]) {
        // «* (Connected)   <uuid> VPN (com.cisco.anyconnect) "Cisco"   [VPN:…]»
        for l in s.lines().filter(|l| l.contains("(Connected)")) {
            let n = l.split('"').nth(1).unwrap_or("VPN").to_owned();
            nombres.push(n);
        }
    }
    let mut interfaces: Vec<String> = Vec::new();
    for i in default_net::get_interfaces() {
        if !i.is_up() {
            continue;
        }
        let Some(ip) = ipv4_util(&i) else { continue };
        let n = i.name.to_lowercase();
        let d = format!(
            "{} {}",
            i.description.clone().unwrap_or_default(),
            i.friendly_name.clone().unwrap_or_default()
        )
        .to_lowercase();
        let por_nombre = n.starts_with("utun") || n.starts_with("ppp") || n.starts_with("ipsec") || n.starts_with("tun")
            || n.starts_with("tap") || n.starts_with("wg");
        let por_desc = ["vpn", "wireguard", "wintun", "tap-windows", "openvpn", "anyconnect", "fortinet", "globalprotect", "pangp", "juniper", "pulse", "zscaler", "netskope", "tailscale", "zerotier"]
            .iter()
            .any(|k| d.contains(k));
        let por_tipo = matches!(
            i.if_type,
            default_net::interface::InterfaceType::Ppp | default_net::interface::InterfaceType::Tunnel
        );
        if por_nombre || por_desc || por_tipo {
            let etiqueta = i.friendly_name.clone().filter(|x| !x.is_empty()).unwrap_or(i.name.clone());
            interfaces.push(format!("{etiqueta} ({ip})"));
        }
    }
    let activa = !nombres.is_empty() || !interfaces.is_empty();
    json!({ "activa": activa, "nombres": nombres, "interfaces": interfaces })
}

// ---------------------------------------------------------------- batería

fn bateria() -> Value {
    #[cfg(target_os = "macos")]
    {
        // «Now drawing from 'AC Power'» / « -InternalBattery-0 (id=…)	85%; charging; 1:20 remaining present: true»
        let Some(s) = comando("pmset", &["-g", "batt"]) else { return json!({ "presente": false }) };
        let corriente = s.contains("'AC Power'");
        let Some(l) = s.lines().find(|l| l.contains("InternalBattery")) else {
            return json!({ "presente": false, "corriente": corriente });
        };
        let tras = l.split('\t').nth(1).unwrap_or("");
        let mut partes = tras.split(';').map(|x| x.trim());
        let nivel = partes.next().and_then(|p| p.trim_end_matches('%').parse::<f64>().ok());
        let estado = match partes.next().unwrap_or("") {
            "charging" => "Cargando",
            "charged" => "Cargada",
            "discharging" => "Usando batería",
            "finishing charge" => "Terminando de cargar",
            "AC attached" => "Conectada, sin cargar",
            _ => if corriente { "Conectada a corriente" } else { "Usando batería" },
        };
        return json!({ "presente": true, "nivel": nivel, "estado": estado, "corriente": corriente });
    }
    #[cfg(windows)]
    {
        use winapi::um::winbase::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut p: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { GetSystemPowerStatus(&mut p) } == 0 || p.BatteryFlag == 128 || p.BatteryFlag == 255 {
            return json!({ "presente": false, "corriente": p.ACLineStatus == 1 });
        }
        let corriente = p.ACLineStatus == 1;
        let nivel = if p.BatteryLifePercent <= 100 { Some(p.BatteryLifePercent as f64) } else { None };
        let estado = if p.BatteryFlag & 8 != 0 {
            "Cargando"
        } else if corriente {
            if nivel == Some(100.0) { "Cargada" } else { "Conectada a corriente" }
        } else {
            "Usando batería"
        };
        return json!({ "presente": true, "nivel": nivel, "estado": estado, "corriente": corriente });
    }
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new("/sys/class/power_supply");
        let leer = |p: std::path::PathBuf| std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
        if let Ok(entradas) = std::fs::read_dir(dir) {
            for e in entradas.flatten() {
                let p = e.path();
                if leer(p.join("type")).as_deref() != Some("Battery") {
                    continue;
                }
                let nivel = leer(p.join("capacity")).and_then(|x| x.parse::<f64>().ok());
                let st = leer(p.join("status")).unwrap_or_default();
                let estado = match st.as_str() {
                    "Charging" => "Cargando",
                    "Full" => "Cargada",
                    "Discharging" => "Usando batería",
                    "Not charging" => "Conectada, sin cargar",
                    _ => "Desconocido",
                };
                return json!({ "presente": true, "nivel": nivel, "estado": estado, "corriente": st != "Discharging" });
            }
        }
        return json!({ "presente": false });
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    json!({ "presente": false })
}
