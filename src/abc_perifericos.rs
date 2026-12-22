//! abcDesk: periféricos conectados al equipo y dirección MAC privada/rotativa.
//!
//! - Periféricos: teclados, mouse, monitores, cámaras, audio, impresoras, Bluetooth, USB, almacenamiento…
//!   (macOS: system_profiler; Windows: Get-PnpDevice; Linux: lsusb). El servicio los informa al servidor cada hora o
//!   cuando el panel lo pide en el latido; la ventana muestra su propia detección (al abrir, cada hora o al pulsar
//!   «Actualizar»).
//! - MAC: compara la dirección en uso con la física. Una dirección administrada localmente distinta de la física es
//!   una dirección privada (macOS «Dirección Wi-Fi privada», Windows «direcciones de hardware aleatorias») y puede
//!   cambiar; el servidor la recibe en un campo dedicado.
use serde_json::{json, Value};
use std::{
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

const CADA: Duration = Duration::from_secs(3600);

fn comando(programa: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new(programa);
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let o = c.output().ok()?;
    if !o.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&o.stdout).to_string())
}

fn item(tipo: &str, nombre: &str, fabricante: &str, conexion: &str, estado: &str, id: &str) -> Value {
    json!({ "tipo": tipo, "nombre": nombre.trim(), "fabricante": fabricante.trim(), "conexion": conexion, "estado": estado, "id": id.trim() })
}

// ---------------------------------------------------------------- periféricos

pub fn listar() -> Vec<Value> {
    let mut v = listar_so();
    v.retain(|x| !x["nombre"].as_str().unwrap_or("").is_empty());
    v.sort_by(|a, b| {
        (a["tipo"].as_str().unwrap_or(""), a["nombre"].as_str().unwrap_or("")).cmp(&(b["tipo"].as_str().unwrap_or(""), b["nombre"].as_str().unwrap_or("")))
    });
    v.dedup_by(|a, b| a["tipo"] == b["tipo"] && a["nombre"] == b["nombre"] && a["id"] == b["id"]);
    v.truncate(500);
    v
}

#[cfg(target_os = "macos")]
fn listar_so() -> Vec<Value> {
    let mut v = Vec::new();
    let Some(s) = comando(
        "system_profiler",
        &["-json", "-detailLevel", "mini", "SPUSBDataType", "SPBluetoothDataType", "SPDisplaysDataType", "SPAudioDataType", "SPPrintersDataType", "SPCameraDataType", "SPThunderboltDataType"],
    ) else {
        return v;
    };
    let Ok(j) = serde_json::from_str::<Value>(&s) else { return v };
    let txt = |x: &Value, k: &str| x[k].as_str().unwrap_or("").to_owned();
    // USB: los buses (raíz) no son periféricos; sí todo lo que cuelga de ellos.
    fn usb(items: &Value, v: &mut Vec<Value>) {
        for d in items.as_array().cloned().unwrap_or_default() {
            let nombre = d["_name"].as_str().unwrap_or("");
            let fab = d["manufacturer"].as_str().unwrap_or("");
            let id = format!("{}:{}", d["vendor_id"].as_str().unwrap_or(""), d["product_id"].as_str().unwrap_or(""));
            let tipo = if nombre.to_lowercase().contains("hub") { "Hub USB" } else { "USB" };
            v.push(item(tipo, nombre, fab, "USB", "Conectado", &id));
            usb(&d["_items"], v);
        }
    }
    for bus in j["SPUSBDataType"].as_array().cloned().unwrap_or_default() {
        usb(&bus["_items"], &mut v);
    }
    for bt in j["SPBluetoothDataType"].as_array().cloned().unwrap_or_default() {
        for (clave, estado) in [("device_connected", "Conectado"), ("device_not_connected", "Emparejado, desconectado")] {
            for d in bt[clave].as_array().cloned().unwrap_or_default() {
                if let Some((nombre, datos)) = d.as_object().and_then(|o| o.iter().next()) {
                    let tipo = match datos["device_minorType"].as_str().unwrap_or("") {
                        "Keyboard" => "Teclado",
                        "Mouse" | "Trackpad" => "Mouse",
                        "Headphones" | "Headset" | "Speaker" => "Audio",
                        _ => "Bluetooth",
                    };
                    v.push(item(tipo, nombre, &txt(datos, "device_vendorID"), "Bluetooth", estado, &txt(datos, "device_address")));
                }
            }
        }
    }
    for gpu in j["SPDisplaysDataType"].as_array().cloned().unwrap_or_default() {
        for d in gpu["spdisplays_ndrvs"].as_array().cloned().unwrap_or_default() {
            let interna = d["spdisplays_connection_type"].as_str().map(|x| x.contains("internal")).unwrap_or(false)
                || txt(&d, "_name").contains("Color LCD");
            let res = txt(&d, "_spdisplays_resolution");
            v.push(item("Monitor", &txt(&d, "_name"), &txt(&d, "_spdisplays_display-vendor-id"), if interna { "Interna" } else { "Video" }, if res.is_empty() { "Conectado" } else { &res }, &txt(&d, "_spdisplays_display-serial-number")));
        }
    }
    for a in j["SPAudioDataType"].as_array().cloned().unwrap_or_default() {
        for d in a["_items"].as_array().cloned().unwrap_or_default() {
            let transporte = txt(&d, "coreaudio_device_transport").replace("coreaudio_device_type_", "");
            let es_entrada = d["coreaudio_device_input"].is_number() || d["coreaudio_input_source"].is_string();
            v.push(item(if es_entrada { "Micrófono / audio" } else { "Audio" }, &txt(&d, "_name"), &txt(&d, "coreaudio_device_manufacturer"), &transporte, "Disponible", ""));
        }
    }
    for p in j["SPPrintersDataType"].as_array().cloned().unwrap_or_default() {
        // La URI puede traer usuario y clave (ipp://usuario:clave@host): se informa sin ellos.
        let uri = txt(&p, "uri");
        let uri = match (uri.find("://"), uri.rfind('@')) {
            (Some(i), Some(j)) if j > i => format!("{}{}", &uri[..i + 3], &uri[j + 1..]),
            _ => uri,
        };
        let conexion = match uri.split("://").next().unwrap_or("") {
            "dnssd" => "Red (Bonjour)",
            "ipp" | "ipps" | "http" | "https" => "Red (IPP)",
            "usb" => "USB",
            "lpd" | "socket" | "smb" => "Red",
            _ => "",
        };
        let estado = match txt(&p, "status").as_str() {
            "idle" => "Disponible".to_owned(),
            "offline" => "Sin conexión".to_owned(),
            "printing" | "processing" => "Imprimiendo".to_owned(),
            "stopped" => "Detenida".to_owned(),
            x => x.to_owned(),
        };
        v.push(item("Impresora", &txt(&p, "_name"), "", conexion, &estado, &uri));
    }
    for c in j["SPCameraDataType"].as_array().cloned().unwrap_or_default() {
        v.push(item("Cámara", &txt(&c, "_name"), "", "", "Disponible", &txt(&c, "spcamera_unique-id")));
    }
    for t in j["SPThunderboltDataType"].as_array().cloned().unwrap_or_default() {
        for d in t["_items"].as_array().cloned().unwrap_or_default() {
            v.push(item("Thunderbolt", &txt(&d, "_name"), &txt(&d, "vendor_name_key"), "Thunderbolt", "Conectado", &txt(&d, "device_id_key")));
        }
    }
    v
}

#[cfg(windows)]
fn listar_so() -> Vec<Value> {
    let script = "$c='Keyboard','Mouse','Monitor','Printer','PrintQueue','Camera','Image','AudioEndpoint','Media','Bluetooth','USB','HIDClass','DiskDrive','SmartCardReader','Biometric','WPD','Ports'; \
        Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object { $c -contains $_.Class } | \
        Select-Object FriendlyName,Class,Manufacturer,Status,InstanceId | ConvertTo-Json -Compress";
    let Some(s) = comando("powershell", &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]) else {
        return vec![];
    };
    let j: Value = serde_json::from_str(s.trim()).unwrap_or(Value::Null);
    let lista = if j.is_array() { j.as_array().cloned().unwrap_or_default() } else if j.is_object() { vec![j] } else { vec![] };
    lista
        .iter()
        .map(|d| {
            let clase = d["Class"].as_str().unwrap_or("");
            let tipo = match clase {
                "Keyboard" => "Teclado",
                "Mouse" => "Mouse",
                "Monitor" => "Monitor",
                "Printer" | "PrintQueue" => "Impresora",
                "Camera" | "Image" => "Cámara",
                "AudioEndpoint" | "Media" => "Audio",
                "Bluetooth" => "Bluetooth",
                "USB" => "USB",
                "HIDClass" => "Dispositivo HID",
                "DiskDrive" => "Almacenamiento",
                "SmartCardReader" => "Lector de tarjetas",
                "Biometric" => "Biométrico",
                "WPD" => "Dispositivo portátil",
                "Ports" => "Puerto serie",
                x => x,
            };
            let id = d["InstanceId"].as_str().unwrap_or("");
            let conexion = id.split('\\').next().unwrap_or("").to_uppercase();
            let conexion = match conexion.as_str() {
                "USB" | "USBSTOR" => "USB",
                "BTHENUM" | "BTHLE" | "BTHLEDEVICE" => "Bluetooth",
                "HID" => "HID",
                "DISPLAY" => "Video",
                "SWD" => "Software",
                "PCI" => "PCI",
                "SCSI" => "SATA/SCSI",
                x => x,
            };
            let estado = match d["Status"].as_str().unwrap_or("") {
                "OK" => "Conectado",
                "Error" => "Con error",
                "Degraded" => "Degradado",
                "Unknown" => "Desconocido",
                x => x,
            };
            item(tipo, d["FriendlyName"].as_str().unwrap_or(""), d["Manufacturer"].as_str().unwrap_or(""), conexion, estado, id)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn listar_so() -> Vec<Value> {
    let mut v = Vec::new();
    for l in comando("lsusb", &[]).unwrap_or_default().lines() {
        // «Bus 001 Device 002: ID 8087:0024 Intel Corp. Integrated Rate Matching Hub»
        if let Some((_, resto)) = l.split_once(" ID ") {
            let (id, nombre) = resto.split_once(' ').unwrap_or((resto, ""));
            let tipo = if nombre.to_lowercase().contains("hub") { "Hub USB" } else { "USB" };
            v.push(item(tipo, nombre, "", "USB", "Conectado", id));
        }
    }
    if let Ok(ent) = std::fs::read_dir("/sys/class/drm") {
        for e in ent.flatten() {
            let p = e.path();
            if std::fs::read_to_string(p.join("status")).map(|s| s.trim() == "connected").unwrap_or(false) {
                v.push(item("Monitor", &e.file_name().to_string_lossy(), "", "Video", "Conectado", ""));
            }
        }
    }
    v
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn listar_so() -> Vec<Value> {
    vec![]
}

// ---------------------------------------------------------------- MAC privada / rotativa

fn normal(mac: &str) -> String {
    mac.trim().to_uppercase().replace('-', ":")
}

/// Bit «administrada localmente» (segundo bit del primer octeto): direcciones aleatorias o privadas.
fn es_local(mac: &str) -> bool {
    u8::from_str_radix(mac.get(0..2).unwrap_or("00"), 16).map(|b| b & 0x02 != 0).unwrap_or(false)
}

/// Dirección MAC en uso y física de la interfaz principal; `rotativa`: es privada y puede cambiar.
pub fn info_mac() -> Value {
    let Ok(i) = default_net::get_default_interface() else { return json!({ "rotativa": false }) };
    let actual = i.mac_addr.as_ref().map(|m| normal(&m.address())).unwrap_or_default();
    let mut fisica = String::new();
    #[cfg(target_os = "macos")]
    if let Some(s) = comando("networksetup", &["-listallhardwareports"]) {
        let mut dev = false;
        for l in s.lines() {
            if let Some(d) = l.strip_prefix("Device: ") {
                dev = d.trim() == i.name;
            } else if let Some(m) = l.strip_prefix("Ethernet Address: ") {
                if dev {
                    fisica = normal(m);
                    break;
                }
            }
        }
    }
    #[cfg(windows)]
    if let Some(s) = comando(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", &format!("(Get-NetAdapter -InterfaceIndex {} -ErrorAction SilentlyContinue).PermanentAddress", i.index)],
    ) {
        let m = s.trim().replace('-', "");
        if m.len() == 12 {
            fisica = (0..6).map(|k| &m[k * 2..k * 2 + 2]).collect::<Vec<_>>().join(":").to_uppercase();
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(s) = comando("ethtool", &["-P", &i.name]) {
        if let Some(m) = s.split(": ").nth(1) {
            fisica = normal(m);
        }
    }
    let privada = !actual.is_empty() && es_local(&actual) && (fisica.is_empty() || fisica != actual);
    let nota = if !privada {
        "".to_owned()
    } else if cfg!(target_os = "macos") {
        "La dirección Wi-Fi privada de macOS está activa: la dirección MAC está configurada para rotar y puede cambiar.".to_owned()
    } else if cfg!(windows) {
        "Las direcciones de hardware aleatorias de Windows están activas: la dirección MAC puede cambiar.".to_owned()
    } else {
        "La dirección MAC es aleatoria y puede cambiar.".to_owned()
    };
    json!({ "interfaz": i.name, "mac": actual, "macFisica": fisica, "rotativa": privada, "nota": nota })
}

// ---------------------------------------------------------------- informe al servidor (proceso del servicio)

struct Envio {
    ultimo: Option<Instant>,
    enviando: bool,
}
static ENVIO: Mutex<Envio> = Mutex::new(Envio { ultimo: None, enviando: false });

/// Con cada latido: informa cada hora, o de inmediato si el panel lo pidió.
pub fn en_latido(url_latido: &str, id: &str, pedido: bool) {
    {
        let mut e = ENVIO.lock().unwrap();
        if e.enviando || (!pedido && e.ultimo.map(|t| t.elapsed() < CADA).unwrap_or(false)) {
            return;
        }
        e.enviando = true;
        e.ultimo = Some(Instant::now());
    }
    let (url, id) = (url_latido.trim_end_matches("/api/heartbeat").to_owned(), id.to_owned());
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let lista = listar();
        let cuerpo = json!({
            "id": id, "uuid": crate::encode64(hbb_common::get_uuid()),
            "so": if cfg!(target_os = "macos") { "macos" } else if cfg!(windows) { "windows" } else { "linux" },
            "perifericos": lista, "red": info_mac(), "pedido": pedido,
        });
        // Sin conexión: se reintenta en el próximo ciclo, sin registrar el fallo.
        if crate::post_request_sync(format!("{url}/api/abc/perifericos"), cuerpo.to_string(), "").is_ok() {
            hbb_common::log::info!("abc: periféricos informados ({} dispositivos, {} ms)", lista.len(), t0.elapsed().as_millis());
        } else {
            ENVIO.lock().unwrap().ultimo = None;
        }
        ENVIO.lock().unwrap().enviando = false;
    });
}

// ---------------------------------------------------------------- ventana

struct Vista {
    datos: Option<Value>,
    ocupado: bool,
    en: Option<Instant>,
}
static VISTA: Mutex<Vista> = Mutex::new(Vista { datos: None, ocupado: false, en: None });

/// Detección para la ventana (en segundo plano). `forzar`: el botón «Actualizar».
pub fn detectar_ui(forzar: bool) {
    {
        let mut v = VISTA.lock().unwrap();
        if v.ocupado || (!forzar && v.en.map(|t| t.elapsed() < CADA).unwrap_or(false)) {
            return;
        }
        v.ocupado = true;
    }
    std::thread::spawn(|| {
        let lista = listar();
        let d = json!({ "lista": lista, "hora": chrono::Local::now().format("%H:%M:%S").to_string() });
        let mut v = VISTA.lock().unwrap();
        v.datos = Some(d);
        v.ocupado = false;
        v.en = Some(Instant::now());
    });
}

pub fn datos_ui_json() -> String {
    detectar_ui(false);
    let v = VISTA.lock().unwrap();
    let mut d = v.datos.clone().unwrap_or(json!({ "lista": [] }));
    d["cargando"] = json!(v.ocupado);
    d.to_string()
}

// ---------------------------------------------------------------- desactivar la MAC rotativa (tarea del panel)

/// Desactiva la dirección MAC privada/rotativa. Windows y Linux lo hacen solos (el servicio tiene permisos);
/// macOS no permite cambiarlo sin la persona del equipo (o un perfil MDM): se le muestran los pasos y se abren los
/// ajustes de Wi-Fi. Después se vuelve a revisar la MAC y se informa al servidor.
pub fn fijar_mac(url_latido: &str, id: &str) -> Result<String, String> {
    let antes = info_mac();
    if antes["rotativa"].as_bool() != Some(true) {
        return Ok("La dirección MAC ya es fija.".into());
    }
    let r = fijar_mac_so(antes["interfaz"].as_str().unwrap_or(""));
    let (url, id) = (url_latido.to_owned(), id.to_owned());
    std::thread::spawn(move || {
        // Se revisa durante 10 minutos (en macOS espera a que la persona cambie el ajuste).
        for _ in 0..20 {
            std::thread::sleep(Duration::from_secs(30));
            if info_mac()["rotativa"].as_bool() == Some(false) {
                hbb_common::log::info!("abc: la dirección MAC quedó fija");
                break;
            }
        }
        en_latido(&url, &id, true);
    });
    r
}

#[cfg(windows)]
fn fijar_mac_so(_interfaz: &str) -> Result<String, String> {
    let script = "$a = Get-NetAdapter -Physical -ErrorAction SilentlyContinue | Where-Object { $_.NdisPhysicalMedium -eq 9 -or $_.PhysicalMediaType -match '802.11' }; \
        foreach ($x in $a) { netsh wlan set randomization enabled=no interface=\"$($x.Name)\" | Out-Null; Restart-NetAdapter -Name $x.Name -Confirm:$false -ErrorAction SilentlyContinue }; \
        ($a | ForEach-Object { $_.Name }) -join ', '";
    let s = comando("powershell", &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
        .ok_or("No se pudo cambiar el ajuste (se requieren permisos de administrador).")?;
    let n = s.trim();
    if n.is_empty() {
        return Err("No se encontraron adaptadores Wi-Fi.".into());
    }
    hbb_common::log::info!("abc: direcciones de hardware aleatorias desactivadas en {n} (pedido del panel)");
    Ok(format!("Direcciones aleatorias desactivadas en {n}; el adaptador se reinició."))
}

#[cfg(target_os = "linux")]
fn fijar_mac_so(interfaz: &str) -> Result<String, String> {
    let s = comando("nmcli", &["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"]).ok_or("NetworkManager no está disponible.")?;
    let con = s.lines().find_map(|l| l.rsplit_once(':').filter(|(_, d)| *d == interfaz).map(|(n, _)| n.to_owned())).ok_or("No se encontró la conexión activa.")?;
    for (k, v) in [("802-11-wireless.cloned-mac-address", "permanent"), ("802-3-ethernet.cloned-mac-address", "permanent")] {
        let _ = comando("nmcli", &["connection", "modify", &con, k, v]);
    }
    comando("nmcli", &["connection", "up", &con]).ok_or("No se pudo reactivar la conexión.")?;
    hbb_common::log::info!("abc: MAC fija en la conexión {con} (pedido del panel)");
    Ok(format!("MAC física aplicada a la conexión {con}."))
}

#[cfg(target_os = "macos")]
fn fijar_mac_so(interfaz: &str) -> Result<String, String> {
    let _ = Command::new("open").arg("x-apple.systempreferences:com.apple.wifi-settings-extension").status();
    let texto = format!(
        "Soporte de abc solicita desactivar la dirección Wi-Fi privada de este Mac ({interfaz}).\\n\\n\
1. En Ajustes del Sistema → Wi-Fi, pulse «Detalles…» junto a la red conectada.\\n\
2. En «Dirección Wi-Fi privada» elija «Desactivada».\\n\
3. Pulse «Aceptar». La red se reconecta en unos segundos."
    );
    let script = format!("display dialog \"{texto}\" with title \"abcDesk\" buttons {{\"Entendido\"}} default button 1 with icon caution giving up after 600");
    // En segundo plano para no bloquear la tarea mientras la persona lee el aviso.
    std::thread::spawn(move || {
        let _ = Command::new("osascript").arg("-e").arg(script).status();
    });
    hbb_common::log::info!("abc: se pidió a la persona desactivar la dirección Wi-Fi privada (pedido del panel)");
    Ok("macOS no permite cambiarlo de forma remota: se mostraron los pasos a la persona y se abrieron los ajustes de Wi-Fi. El panel verá el cambio en el próximo informe.".into())
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn fijar_mac_so(_interfaz: &str) -> Result<String, String> {
    Err("No disponible en este sistema.".into())
}
