//! abcDesk: diagnóstico de conectividad a un setlist de destinos enviado por el servidor (tarea firmada
//! «diagnostico»). Por destino: resolución DNS, ICMP (ping del sistema), TCP, UDP, certificado TLS y speedtest
//! interno contra un servidor abcDesk. Los resultados se envían a `/api/abc/diagnostico` asociados al equipo.
//!
//! Todas las pruebas tienen tiempo límite y sólo usan herramientas del sistema o la biblioteca estándar; el código
//! de las tres plataformas compila en cualquiera de ellas (ramas `cfg!(…)`).

use hbb_common::{log, regex::Regex};
use serde_json::{json, Value};
use std::{
    io::Read,
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    process::Command,
    time::{Duration, Instant},
};

const T_TCP: Duration = Duration::from_secs(4);
const T_UDP: Duration = Duration::from_secs(2);
const MAX_DESTINOS: usize = 50;
const MAX_PUERTOS: usize = 20;
const MAX_MB: u64 = 100;

fn ms(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

fn host_valido(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:_".contains(c))
}

// ---------------------------------------------------------------- DNS

fn resolver(host: &str) -> (Value, Vec<SocketAddr>) {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return (json!({ "ok": true, "ms": 0.0, "ips": [ip.to_string()], "nota": "El destino es una IP: no requiere resolución." }), vec![SocketAddr::new(ip, 0)]);
    }
    let t = Instant::now();
    match (host, 0u16).to_socket_addrs() {
        Ok(it) => {
            let addrs: Vec<SocketAddr> = it.collect();
            let mut ips: Vec<String> = addrs.iter().map(|a| a.ip().to_string()).collect();
            ips.dedup();
            (json!({ "ok": !addrs.is_empty(), "ms": ms(t), "ips": ips }), addrs)
        }
        Err(e) => (json!({ "ok": false, "ms": ms(t), "ips": [], "error": format!("No se pudo resolver: {e}") }), vec![]),
    }
}

/// Servidores DNS configurados en el equipo.
fn servidores_dns() -> Vec<String> {
    let mut v: Vec<String> = if cfg!(target_os = "macos") {
        let s = Command::new("scutil").arg("--dns").output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        s.lines().filter_map(|l| l.trim().strip_prefix("nameserver[").and_then(|r| r.split(':').nth(1).map(|x| x.trim().to_owned()))).collect()
    } else if cfg!(windows) {
        let s = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", "Get-DnsClientServerAddress | Select-Object -ExpandProperty ServerAddresses"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        s.lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect()
    } else {
        std::fs::read_to_string("/etc/resolv.conf")
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver").map(|x| x.trim().to_owned()))
            .collect()
    };
    v.sort();
    v.dedup();
    v.truncate(10);
    v
}

// ---------------------------------------------------------------- ICMP

fn icmp(host: &str) -> Value {
    let mut c = Command::new("ping");
    if cfg!(windows) {
        c.args(["-n", "4", "-w", "2000", host]);
    } else if cfg!(target_os = "macos") {
        c.args(["-c", "4", "-i", "0.3", "-t", "8", host]);
    } else {
        c.args(["-c", "4", "-i", "0.3", "-W", "2", host]);
    }
    let t = Instant::now();
    let o = match c.output() {
        Ok(o) => o,
        Err(e) => return json!({ "ok": false, "error": format!("No se pudo ejecutar ping: {e}") }),
    };
    let s = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let num = |re: &str| Regex::new(re).ok().and_then(|r| r.captures(&s)).and_then(|c| c.get(1)).and_then(|m| m.as_str().replace(',', ".").parse::<f64>().ok());
    let enviados = num(r"(\d+) packets transmitted").or_else(|| num(r"(?i)(?:Sent|enviados)\s*=\s*(\d+)")).unwrap_or(4.0);
    let recibidos = num(r"(\d+) (?:packets )?received").or_else(|| num(r"(?i)(?:Received|recibidos)\s*=\s*(\d+)")).unwrap_or(0.0);
    let rtt = num(r"= [\d.]+/([\d.]+)/").or_else(|| num(r"(?i)(?:Average|Media|Promedio)\s*=\s*(\d+)\s*ms"));
    let perdida = if enviados > 0.0 { ((enviados - recibidos) / enviados * 100.0).round() } else { 100.0 };
    let mut r = json!({ "ok": recibidos > 0.0, "enviados": enviados, "recibidos": recibidos, "perdida": perdida, "rttMs": rtt, "ms": ms(t) });
    if recibidos == 0.0 {
        r["error"] = json!(s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("Sin respuesta").trim().chars().take(200).collect::<String>());
    }
    r
}

// ---------------------------------------------------------------- TCP

fn tcp(addrs: &[SocketAddr], puerto: u16) -> Value {
    let Some(ip) = preferida(addrs) else {
        return json!({ "puerto": puerto, "ok": false, "error": "Sin dirección (falló el DNS)." });
    };
    let a = SocketAddr::new(ip, puerto);
    let t = Instant::now();
    match TcpStream::connect_timeout(&a, T_TCP) {
        Ok(_) => json!({ "puerto": puerto, "ok": true, "ms": ms(t), "ip": ip.to_string() }),
        Err(e) => {
            let detalle = match e.kind() {
                std::io::ErrorKind::ConnectionRefused => "Conexión rechazada (puerto cerrado).".to_owned(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "Sin respuesta (filtrado por un firewall o equipo apagado).".to_owned(),
                _ => e.to_string(),
            };
            json!({ "puerto": puerto, "ok": false, "ms": ms(t), "ip": ip.to_string(), "error": detalle })
        }
    }
}

fn preferida(addrs: &[SocketAddr]) -> Option<IpAddr> {
    addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()).map(|a| a.ip())
}

// ---------------------------------------------------------------- UDP

/// Consulta DNS tipo A (para sondear el puerto 53).
fn consulta_dns(nombre: &str) -> Vec<u8> {
    let mut q = vec![0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for parte in nombre.split('.').filter(|x| !x.is_empty()) {
        q.push(parte.len().min(63) as u8);
        q.extend(parte.bytes().take(63));
    }
    q.extend([0, 0, 1, 0, 1]);
    q
}

fn udp(addrs: &[SocketAddr], puerto: u16, consulta: &str) -> Value {
    let Some(ip) = preferida(addrs) else {
        return json!({ "puerto": puerto, "ok": false, "estado": "error", "error": "Sin dirección (falló el DNS)." });
    };
    let destino = SocketAddr::new(ip, puerto);
    let local = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let sock = match UdpSocket::bind(local).and_then(|s| s.connect(destino).map(|_| s)) {
        Ok(s) => s,
        Err(e) => return json!({ "puerto": puerto, "ok": false, "estado": "error", "error": e.to_string() }),
    };
    let _ = sock.set_read_timeout(Some(T_UDP));
    let carga: Vec<u8> = match puerto {
        53 => consulta_dns(if consulta.is_empty() { "abc.cl" } else { consulta }),
        123 => {
            let mut v = vec![0u8; 48];
            v[0] = 0x1b; // NTP v3, cliente
            v
        }
        _ => b"abcdesk-diagnostico\n".to_vec(),
    };
    let t = Instant::now();
    let mut buf = [0u8; 1500];
    for _ in 0..2 {
        if let Err(e) = sock.send(&carga) {
            if e.kind() == std::io::ErrorKind::ConnectionRefused {
                return json!({ "puerto": puerto, "ok": false, "estado": "cerrado", "ms": ms(t), "ip": ip.to_string(), "error": "Puerto cerrado (ICMP puerto inalcanzable)." });
            }
            return json!({ "puerto": puerto, "ok": false, "estado": "error", "ip": ip.to_string(), "error": e.to_string() });
        }
        match sock.recv(&mut buf) {
            Ok(n) => return json!({ "puerto": puerto, "ok": true, "estado": "respondio", "ms": ms(t), "ip": ip.to_string(), "bytes": n }),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return json!({ "puerto": puerto, "ok": false, "estado": "cerrado", "ms": ms(t), "ip": ip.to_string(), "error": "Puerto cerrado (ICMP puerto inalcanzable)." });
            }
            Err(_) => {}
        }
    }
    // UDP no confirma: sin respuesta puede ser un servicio que no contesta a esta sonda o un filtro.
    json!({ "puerto": puerto, "ok": false, "estado": "sin_respuesta", "ms": ms(t), "ip": ip.to_string(), "error": "Sin respuesta: abierto sin contestar a la sonda, o filtrado." })
}

// ---------------------------------------------------------------- TLS

/// Lee un TLV DER: (etiqueta, inicio del contenido, largo).
fn tlv(b: &[u8], p: usize) -> Option<(u8, usize, usize)> {
    let tag = *b.get(p)?;
    let l0 = *b.get(p + 1)? as usize;
    if l0 < 0x80 {
        return Some((tag, p + 2, l0));
    }
    let n = l0 & 0x7f;
    if n == 0 || n > 4 {
        return None;
    }
    let mut l = 0usize;
    for i in 0..n {
        l = (l << 8) | *b.get(p + 2 + i)? as usize;
    }
    Some((tag, p + 2 + n, l))
}

/// CN (o, si no hay, O) de un Name X.509.
fn nombre_x509(b: &[u8], ini: usize, len: usize) -> String {
    let (mut cn, mut org) = (String::new(), String::new());
    let fin = ini + len;
    let mut p = ini;
    while p < fin {
        let Some((_, c_set, l_set)) = tlv(b, p) else { break };
        if let Some((_, c_seq, _)) = tlv(b, c_set) {
            if let Some((0x06, c_oid, l_oid)) = tlv(b, c_seq) {
                let oid = &b[c_oid..(c_oid + l_oid).min(b.len())];
                if let Some((_, c_v, l_v)) = tlv(b, c_oid + l_oid) {
                    let v = String::from_utf8_lossy(&b[c_v..(c_v + l_v).min(b.len())]).to_string();
                    if oid == [0x55, 0x04, 0x03] {
                        cn = v;
                    } else if oid == [0x55, 0x04, 0x0a] {
                        org = v;
                    }
                }
            }
        }
        p = c_set + l_set;
    }
    if cn.is_empty() { org } else { cn }
}

fn tiempo_x509(b: &[u8], p: usize) -> Option<(chrono::NaiveDateTime, usize)> {
    let (tag, c, l) = tlv(b, p)?;
    let s = std::str::from_utf8(b.get(c..c + l)?).ok()?.trim_end_matches('Z');
    let s = if tag == 0x17 {
        let yy: i32 = s.get(0..2)?.parse().ok()?;
        format!("{}{}", if yy >= 50 { 19 } else { 20 }, s)
    } else {
        s.to_owned()
    };
    let t = chrono::NaiveDateTime::parse_from_str(s.get(0..14)?, "%Y%m%d%H%M%S").ok()?;
    Some((t, c + l))
}

/// Sujeto, emisor y vigencia de un certificado (DER), sin dependencias externas.
fn datos_certificado(der: &[u8]) -> Option<Value> {
    let (_, c_cert, _) = tlv(der, 0)?;
    let (_, c_tbs, _) = tlv(der, c_cert)?;
    let mut p = c_tbs;
    let (tag, c, l) = tlv(der, p)?;
    if tag == 0xa0 {
        p = c + l; // versión
    }
    let (_, c, l) = tlv(der, p)?; // número de serie
    let serie = hex::encode(der.get(c..c + l)?);
    p = c + l;
    let (_, c, l) = tlv(der, p)?; // algoritmo de firma
    p = c + l;
    let (_, c_em, l_em) = tlv(der, p)?; // emisor
    let emisor = nombre_x509(der, c_em, l_em);
    p = c_em + l_em;
    let (_, c_val, _) = tlv(der, p)?; // vigencia
    let (desde, sig) = tiempo_x509(der, c_val)?;
    let (hasta, _) = tiempo_x509(der, sig)?;
    let (_, c_val2, l_val2) = tlv(der, p)?;
    let (_, c_su, l_su) = tlv(der, c_val2 + l_val2)?; // sujeto
    let sujeto = nombre_x509(der, c_su, l_su);
    let ahora = chrono::Utc::now().naive_utc();
    Some(json!({
        "sujeto": sujeto, "emisor": emisor, "serie": serie,
        "desde": desde.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "hasta": hasta.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "diasRestantes": (hasta - ahora).num_days(),
        "vigente": ahora >= desde && ahora <= hasta,
    }))
}

fn tls(host: &str, addrs: &[SocketAddr], puerto: u16) -> Value {
    let Some(ip) = preferida(addrs) else {
        return json!({ "puerto": puerto, "ok": false, "error": "Sin dirección (falló el DNS)." });
    };
    let a = SocketAddr::new(ip, puerto);
    let conectar = || -> Result<TcpStream, String> {
        let s = TcpStream::connect_timeout(&a, T_TCP).map_err(|e| format!("No se pudo conectar por TCP: {e}"))?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(8)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(8)));
        Ok(s)
    };
    let t = Instant::now();
    // 1) Validación con el almacén de certificados del sistema (lo que vería cualquier aplicación del equipo).
    let validacion = native_tls::TlsConnector::new().map_err(|e| e.to_string()).and_then(|cx| {
        let s = conectar()?;
        cx.connect(host, s).map_err(|e| e.to_string())
    });
    let tiempo = ms(t);
    let (valido, error, mut der) = match validacion {
        Ok(s) => (true, None, s.peer_certificate().ok().flatten().and_then(|c| c.to_der().ok())),
        Err(e) => (false, Some(e), None),
    };
    // 2) Si no es válido, se obtiene el certificado igual para mostrar por qué (vencido, otro nombre, emisor desconocido).
    if der.is_none() {
        if let Ok(cx) = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).danger_accept_invalid_hostnames(true).build() {
            if let Ok(s) = conectar() {
                if let Ok(s) = cx.connect(host, s) {
                    der = s.peer_certificate().ok().flatten().and_then(|c| c.to_der().ok());
                }
            }
        }
    }
    let mut r = json!({ "puerto": puerto, "ok": valido, "valido": valido, "ms": tiempo, "ip": ip.to_string() });
    if let Some(e) = error {
        r["error"] = json!(e.chars().take(300).collect::<String>());
    }
    if let Some(c) = der.as_deref().and_then(datos_certificado) {
        r["certificado"] = c;
    }
    r
}

// ---------------------------------------------------------------- speedtest

fn speedtest(base: &str, mb_bajada: u64, mb_subida: u64, id: &str, uuid: &str) -> Value {
    // abcDesk: la prueba lleva la identidad del equipo, así que sólo va por HTTPS.
    if !base.starts_with("https://") {
        return json!({ "ok": false, "url": base, "error": "La URL del speedtest debe empezar con https:// (las conexiones van siempre cifradas)." });
    }
    let base = base.trim_end_matches('/');
    let cliente = crate::hbbs_http::create_http_client(hbb_common::tls::TlsType::Rustls, false);
    let cab = |r: reqwest::blocking::RequestBuilder| r.header("x-abc-id", id).header("x-abc-uuid", uuid);
    // Latencia: 5 pedidos pequeños.
    let mut lat = vec![];
    for _ in 0..5 {
        let t = Instant::now();
        match cab(cliente.get(format!("{base}/api/abc/speedtest/ping"))).timeout(Duration::from_secs(5)).send() {
            Ok(r) if r.status().is_success() => lat.push(ms(t)),
            Ok(r) => return json!({ "ok": false, "url": base, "error": format!("El destino respondió HTTP {} (¿es un servidor abcDesk?).", r.status().as_u16()) }),
            Err(e) => return json!({ "ok": false, "url": base, "error": format!("Sin conexión con el destino del speedtest: {e}") }),
        }
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let latencia = lat[lat.len() / 2];
    let jitter = lat.last().unwrap_or(&0.0) - lat.first().unwrap_or(&0.0);
    // Bajada.
    let t = Instant::now();
    let bajada = cab(cliente.get(format!("{base}/api/abc/speedtest/descarga?mb={mb_bajada}")))
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| e.to_string())
        .and_then(|mut r| {
            let mut buf = vec![0u8; 1 << 16];
            let mut n = 0u64;
            loop {
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(k) => n += k as u64,
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(n)
        });
    let seg_b = t.elapsed().as_secs_f64().max(0.001);
    // Subida.
    let cuerpo = vec![0x5au8; (mb_subida * 1_000_000) as usize];
    let t = Instant::now();
    let subida = cab(cliente.post(format!("{base}/api/abc/speedtest/subida")))
        .header("Content-Type", "application/octet-stream")
        .timeout(Duration::from_secs(120))
        .body(cuerpo)
        .send()
        .map_err(|e| e.to_string())
        .and_then(|r| if r.status().is_success() { Ok(mb_subida * 1_000_000) } else { Err(format!("HTTP {}", r.status().as_u16())) });
    let seg_s = t.elapsed().as_secs_f64().max(0.001);
    let mbps = |bytes: u64, s: f64| ((bytes as f64 * 8.0 / s / 1e6) * 10.0).round() / 10.0;
    let mut r = json!({ "ok": bajada.is_ok() && subida.is_ok(), "url": base, "latenciaMs": latencia, "jitterMs": (jitter * 10.0).round() / 10.0 });
    match bajada {
        Ok(n) => { r["bajadaMbps"] = json!(mbps(n, seg_b)); r["mbBajada"] = json!((n as f64 / 1e6 * 10.0).round() / 10.0); }
        Err(e) => r["errorBajada"] = json!(e),
    }
    match subida {
        Ok(n) => { r["subidaMbps"] = json!(mbps(n, seg_s)); r["mbSubida"] = json!(n / 1_000_000); }
        Err(e) => r["errorSubida"] = json!(e),
    }
    r
}

// ---------------------------------------------------------------- ejecución

fn puertos(v: &Value) -> Vec<u16> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_u64()).filter(|p| *p > 0 && *p <= 65535).map(|p| p as u16).take(MAX_PUERTOS).collect())
        .unwrap_or_default()
}

/// Ejecuta el setlist de la tarea, envía los resultados al servidor y devuelve un resumen.
pub fn ejecutar(url_latido: &str, d: &Value, id: &str) -> Result<String, String> {
    let destinos = d["diagnostico"]["destinos"].as_array().cloned().unwrap_or_default();
    if destinos.is_empty() {
        return Err("El setlist no tiene destinos.".into());
    }
    let base = url_latido.trim_end_matches("/api/heartbeat").to_owned();
    let uuid = crate::encode64(hbb_common::get_uuid());
    let inicio = chrono::Utc::now().to_rfc3339();
    let t0 = Instant::now();
    let mut resultados = vec![];
    let mut fallas = 0;
    for dest in destinos.iter().take(MAX_DESTINOS) {
        let host = dest["host"].as_str().unwrap_or_default().trim().to_owned();
        let nombre = dest["nombre"].as_str().unwrap_or(&host).to_owned();
        let mut r = json!({ "nombre": nombre, "host": host });
        let st = &dest["speedtest"];
        let solo_speed = host.is_empty() && st.is_object();
        if !solo_speed && !host_valido(&host) {
            r["error"] = json!("Host no válido.");
            fallas += 1;
            resultados.push(r);
            continue;
        }
        let (dns, addrs) = if solo_speed { (Value::Null, vec![]) } else { resolver(&host) };
        let mut ok_destino = true;
        if dest["dns"].as_bool().unwrap_or(true) && !solo_speed {
            ok_destino &= dns["ok"].as_bool().unwrap_or(false);
            r["dns"] = dns;
        }
        if dest["icmp"].as_bool().unwrap_or(false) {
            let x = icmp(&host);
            ok_destino &= x["ok"].as_bool().unwrap_or(false);
            r["icmp"] = x;
        }
        let tcps: Vec<Value> = puertos(&dest["tcp"]).into_iter().map(|p| tcp(&addrs, p)).collect();
        if !tcps.is_empty() {
            ok_destino &= tcps.iter().all(|x| x["ok"].as_bool().unwrap_or(false));
            r["tcp"] = json!(tcps);
        }
        let consulta = dest["consultaDns"].as_str().unwrap_or_default();
        let udps: Vec<Value> = puertos(&dest["udp"]).into_iter().map(|p| udp(&addrs, p, consulta)).collect();
        if !udps.is_empty() {
            ok_destino &= udps.iter().all(|x| x["estado"] != "cerrado" && x["estado"] != "error");
            r["udp"] = json!(udps);
        }
        if let Some(p) = dest["tls"].as_u64().filter(|p| *p > 0 && *p <= 65535) {
            let x = tls(&host, &addrs, p as u16);
            ok_destino &= x["ok"].as_bool().unwrap_or(false);
            r["tls"] = x;
        }
        if st.is_object() {
            let url = st["url"].as_str().filter(|u| !u.trim().is_empty()).map(|u| u.trim().to_owned()).unwrap_or_else(|| base.clone());
            let x = speedtest(
                &url,
                st["mbBajada"].as_u64().unwrap_or(10).clamp(1, MAX_MB),
                st["mbSubida"].as_u64().unwrap_or(5).clamp(1, MAX_MB),
                id,
                &uuid,
            );
            ok_destino &= x["ok"].as_bool().unwrap_or(false);
            r["speedtest"] = x;
        }
        r["ok"] = json!(ok_destino);
        if !ok_destino {
            fallas += 1;
        }
        resultados.push(r);
    }
    let n = resultados.len();
    let cuerpo = json!({
        "id": id, "uuid": uuid, "tarea": d["id"], "inicio": inicio, "fin": chrono::Utc::now().to_rfc3339(),
        "duracionMs": t0.elapsed().as_millis() as u64,
        "equipo": { "servidoresDns": servidores_dns() },
        "resultados": resultados,
    });
    crate::post_request_sync(format!("{base}/api/abc/diagnostico"), cuerpo.to_string(), "")
        .map_err(|e| format!("Diagnóstico hecho, pero no se pudo enviar al servidor: {e}"))?;
    log::info!("abc: diagnóstico enviado ({n} destinos, {fallas} con fallas, {} ms)", t0.elapsed().as_millis());
    Ok(format!("{n} destinos probados · {fallas} con fallas."))
}
