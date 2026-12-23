//! abcDesk: escritorio remoto desde el panel web.
//!
//! El panel envía una tarea firmada «escritorio» con un identificador de sesión y un token. El equipo captura la
//! pantalla principal, la envía como JPEG al servidor (`/api/abc/escritorio/cuadro`, autenticado con id, uuid, sesión y
//! token) y en la respuesta recibe los eventos de teclado y ratón del navegador, que aplica sólo si la tarea autoriza
//! el control. La sesión termina cuando el panel la cierra, cuando nadie la mira o al cumplirse su duración máxima.
//! Mientras está activa, el ícono de la barra se ve en verde y queda registrada en el log con la persona que se conectó.
use base::message_proto::*;
use hbb_common::{log, protobuf::EnumOrUnknown};
use scrap::{Capturer, Display, TraitCapturer, TraitPixelBuffer};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

static ACTIVAS: AtomicUsize = AtomicUsize::new(0);
const ANCHO_MAX: usize = 1280;
const INTERVALO: Duration = Duration::from_millis(160);
/// Id de conexión ficticio para el módulo de entrada (no choca con las conexiones reales, que son positivas).
const CONN: i32 = -77;

/// Sesiones web activas (se suman a las sesiones remotas para el ícono verde).
pub fn activas() -> usize {
    ACTIVAS.load(Ordering::SeqCst)
}

fn base(url_latido: &str) -> String {
    url_latido.trim_end_matches("/api/heartbeat").to_owned()
}

/// Inicia la sesión en segundo plano (la tarea se informa como hecha de inmediato).
pub fn iniciar(url_latido: &str, d: &Value, id: &str) -> Result<String, String> {
    let e = &d["escritorio"];
    let sesion = e["sesion"].as_str().unwrap_or_default().to_owned();
    let token = e["token"].as_str().unwrap_or_default().to_owned();
    if sesion.is_empty() || token.len() < 20 {
        return Err("La tarea no trae la sesión.".into());
    }
    let control = e["control"].as_bool().unwrap_or(false);
    let minutos = e["minutos"].as_u64().unwrap_or(60).clamp(1, 240);
    let quien = format!(
        "{} <{}>",
        d["soporte"]["nombre"].as_str().unwrap_or("?"),
        d["soporte"]["email"].as_str().unwrap_or("?")
    );
    log::info!(
        "abc: escritorio remoto web iniciado por {quien} desde el panel ({})",
        if control { "con control de teclado y ratón" } else { "sólo visualización" }
    );
    let (url, id) = (base(url_latido), id.to_owned());
    std::thread::spawn(move || {
        ACTIVAS.fetch_add(1, Ordering::SeqCst);
        let r = bucle(&url, &id, &sesion, &token, control, Duration::from_secs(minutos * 60));
        ACTIVAS.fetch_sub(1, Ordering::SeqCst);
        log::info!("abc: escritorio remoto web de {quien} terminado ({r})");
    });
    Ok(if control { "Sesión web iniciada con control.".into() } else { "Sesión web iniciada (sólo visualización).".into() })
}

/// Pantalla principal en coordenadas del sistema de entrada (puntos en macOS, píxeles en Windows/Linux).
fn area() -> (i32, i32, i32, i32) {
    #[cfg(target_os = "macos")]
    {
        let b = core_graphics::display::CGDisplay::main().bounds();
        return (b.origin.x as i32, b.origin.y as i32, b.size.width as i32, b.size.height as i32);
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(d) = Display::primary() {
            let (x, y) = d.origin();
            return (x, y, d.width() as i32, d.height() as i32);
        }
        (0, 0, 1920, 1080)
    }
}

/// BGRA/RGBA → RGB reducido a lo sumo a ANCHO_MAX de ancho (muestreo simple: rápido y suficiente para soporte).
fn a_jpeg(datos: &[u8], ancho: usize, alto: usize, stride: usize, bgra: bool) -> Option<(Vec<u8>, usize, usize)> {
    let paso = ((ancho + ANCHO_MAX - 1) / ANCHO_MAX).max(1);
    let (w, h) = (ancho / paso, alto / paso);
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let fila = y * paso * stride;
        for x in 0..w {
            let i = fila + x * paso * 4;
            if i + 3 >= datos.len() {
                return None;
            }
            if bgra {
                rgb.extend_from_slice(&[datos[i + 2], datos[i + 1], datos[i]]);
            } else {
                rgb.extend_from_slice(&[datos[i], datos[i + 1], datos[i + 2]]);
            }
        }
    }
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 60);
    enc.encode(&rgb, w as u32, h as u32, image::ColorType::Rgb8).ok()?;
    Some((out, w, h))
}

fn bucle(url: &str, id: &str, sesion: &str, token: &str, control: bool, max: Duration) -> String {
    let inicio = Instant::now();
    #[cfg(target_os = "macos")]
    if !crate::platform::macos::is_can_screen_recording(false) {
        let m = "abcDesk no tiene permiso de Grabación de pantalla en este Mac (Ajustes del Sistema - Privacidad y seguridad)";
        enviar(url, id, sesion, token, None, m);
        return m.into();
    }
    #[cfg(target_os = "macos")]
    let control = control && {
        let ok = crate::platform::macos::is_process_trusted(false);
        if !ok {
            log::warn!("abc: sin permiso de Accesibilidad: la sesión web queda sólo de visualización");
        }
        ok
    };
    let mut capturador = match Display::primary().and_then(Capturer::new) {
        Ok(c) => c,
        Err(e) => {
            enviar(url, id, sesion, token, None, &format!("No se pudo capturar la pantalla: {e}"));
            return format!("sin captura: {e}");
        }
    };
    #[cfg(feature = "vram")]
    capturador.set_output_texture(false);
    // abcDesk: sólo HTTPS, con el certificado validado.
    let cliente = reqwest::blocking::Client::builder().use_rustls_tls().https_only(true).timeout(Duration::from_secs(20)).build().ok();
    let Some(cliente) = cliente else { return "sin cliente HTTP".into() };
    let mut ultimo_hash = 0u64;
    let mut fallos = 0;
    loop {
        if inicio.elapsed() > max {
            return "duración máxima".into();
        }
        let t0 = Instant::now();
        let mut cuadro: Option<(Vec<u8>, usize, usize)> = None;
        match capturador.frame(Duration::from_millis(100)) {
            Ok(scrap::Frame::PixelBuffer(pb)) => {
                let bgra = pb.pixfmt() == scrap::Pixfmt::BGRA;
                let stride = pb.stride().first().copied().unwrap_or(pb.width() * 4);
                let h = {
                    use std::hash::{Hash, Hasher};
                    let mut s = std::collections::hash_map::DefaultHasher::new();
                    // Muestra de la imagen: basta para saber si cambió sin recorrer todos los bytes.
                    pb.data().iter().step_by(97).for_each(|b| b.hash(&mut s));
                    s.finish()
                };
                if h != ultimo_hash {
                    cuadro = a_jpeg(pb.data(), pb.width(), pb.height(), stride, bgra);
                    if cuadro.is_some() {
                        ultimo_hash = h;
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        let (x0, y0, aw, ah) = area();
        let mut req = cliente
            .post(format!("{url}/api/abc/escritorio/cuadro"))
            .header("x-abc-id", id)
            .header("x-abc-uuid", crate::encode64(hbb_common::get_uuid()))
            .header("x-abc-sesion", sesion)
            .header("x-abc-token", token)
            .header("x-abc-pantalla", format!("{aw}x{ah}"));
        req = match cuadro {
            Some((jpg, w, h)) => req.header("content-type", "image/jpeg").header("x-abc-tamano", format!("{w}x{h}")).body(jpg),
            None => req.header("content-type", "application/octet-stream").header("x-abc-igual", "1").body(Vec::new()),
        };
        let r = req.send().ok().filter(|r| r.status().is_success()).and_then(|r| r.json::<Value>().ok());
        let Some(r) = r else {
            fallos += 1;
            if fallos > 30 {
                return "el servidor dejó de responder".into();
            }
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        fallos = 0;
        if r["seguir"].as_bool() != Some(true) {
            return r["motivo"].as_str().unwrap_or("cerrada desde el panel").to_owned();
        }
        if control {
            for ev in r["eventos"].as_array().cloned().unwrap_or_default().iter().take(200) {
                aplicar(ev, x0, y0, aw, ah);
            }
        }
        let t = t0.elapsed();
        if t < INTERVALO {
            std::thread::sleep(INTERVALO - t);
        }
    }
}

fn enviar(url: &str, id: &str, sesion: &str, token: &str, _cuadro: Option<Vec<u8>>, error: &str) {
    let Ok(cliente) = reqwest::blocking::Client::builder().use_rustls_tls().https_only(true).build() else { return };
    let _ = cliente
        .post(format!("{url}/api/abc/escritorio/cuadro"))
        .header("x-abc-id", id)
        .header("x-abc-uuid", crate::encode64(hbb_common::get_uuid()))
        .header("x-abc-sesion", sesion)
        .header("x-abc-token", token)
        .header("x-abc-error", urlencoding_simple(error))
        .header("content-type", "application/octet-stream")
        .body(Vec::new())
        .timeout(Duration::from_secs(10))
        .send();
}

fn urlencoding_simple(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || " .,:-_()".contains(c) { c.to_string() } else { "?".into() }).collect()
}

fn modificadores(ev: &Value) -> Vec<EnumOrUnknown<ControlKey>> {
    let mut m = Vec::new();
    if ev["ctrl"].as_bool() == Some(true) {
        m.push(ControlKey::Control.into());
    }
    if ev["shift"].as_bool() == Some(true) {
        m.push(ControlKey::Shift.into());
    }
    if ev["alt"].as_bool() == Some(true) {
        m.push(ControlKey::Alt.into());
    }
    if ev["meta"].as_bool() == Some(true) {
        m.push(ControlKey::Meta.into());
    }
    m
}

fn tecla_control(k: &str) -> Option<ControlKey> {
    Some(match k {
        "Enter" => ControlKey::Return,
        "Backspace" => ControlKey::Backspace,
        "Tab" => ControlKey::Tab,
        "Escape" => ControlKey::Escape,
        "Delete" => ControlKey::Delete,
        "ArrowLeft" => ControlKey::LeftArrow,
        "ArrowRight" => ControlKey::RightArrow,
        "ArrowUp" => ControlKey::UpArrow,
        "ArrowDown" => ControlKey::DownArrow,
        "Home" => ControlKey::Home,
        "End" => ControlKey::End,
        "PageUp" => ControlKey::PageUp,
        "PageDown" => ControlKey::PageDown,
        "Insert" => ControlKey::Insert,
        "F1" => ControlKey::F1,
        "F2" => ControlKey::F2,
        "F3" => ControlKey::F3,
        "F4" => ControlKey::F4,
        "F5" => ControlKey::F5,
        "F6" => ControlKey::F6,
        "F7" => ControlKey::F7,
        "F8" => ControlKey::F8,
        "F9" => ControlKey::F9,
        "F10" => ControlKey::F10,
        "F11" => ControlKey::F11,
        "F12" => ControlKey::F12,
        _ => return None,
    })
}

/// Evento del navegador. Ratón: `{t:"m", a:"move|down|up|wheel", x, y (0..1), b:"left|right|middle", dx, dy}`.
/// Teclado: `{t:"k", key, ctrl, shift, alt, meta}` (se envía al soltar la tecla en el navegador como pulsación completa).
fn aplicar(ev: &Value, x0: i32, y0: i32, aw: i32, ah: i32) {
    use crate::common::input::*;
    match ev["t"].as_str() {
        Some("m") => {
            let x = x0 + (ev["x"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0) * aw as f64) as i32;
            let y = y0 + (ev["y"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0) * ah as f64) as i32;
            let boton = match ev["b"].as_str() {
                Some("right") => MOUSE_BUTTON_RIGHT,
                Some("middle") => MOUSE_BUTTON_WHEEL,
                _ => MOUSE_BUTTON_LEFT,
            };
            let mut m = MouseEvent { x, y, modifiers: modificadores(ev), ..Default::default() };
            match ev["a"].as_str() {
                Some("move") => m.mask = MOUSE_TYPE_MOVE,
                Some("down") => m.mask = MOUSE_TYPE_DOWN | (boton << 3),
                Some("up") => m.mask = MOUSE_TYPE_UP | (boton << 3),
                Some("wheel") => {
                    m.mask = MOUSE_TYPE_WHEEL;
                    m.x = ev["dx"].as_i64().unwrap_or(0).clamp(-20, 20) as i32;
                    m.y = ev["dy"].as_i64().unwrap_or(0).clamp(-20, 20) as i32;
                }
                _ => return,
            }
            crate::server::input_service::handle_mouse(&m, CONN, "".into(), 0, true, false);
        }
        Some("k") => {
            let k = ev["key"].as_str().unwrap_or_default();
            let mods = modificadores(ev);
            let mut e = KeyEvent { press: true, modifiers: mods.clone(), mode: KeyboardMode::Legacy.into(), ..Default::default() };
            if let Some(ck) = tecla_control(k) {
                e.set_control_key(ck);
            } else if k.chars().count() == 1 {
                let c = k.chars().next().unwrap();
                let con_atajo = ev["ctrl"].as_bool() == Some(true) || ev["meta"].as_bool() == Some(true) || ev["alt"].as_bool() == Some(true);
                if con_atajo {
                    e.set_chr(c.to_ascii_lowercase() as u32);
                } else {
                    e.modifiers.clear();
                    e.set_seq(k.to_owned());
                }
            } else {
                return;
            }
            crate::server::input_service::handle_key(&e);
        }
        _ => {}
    }
}

/// Sólo para mostrar el estado en el log de inicio.
pub fn _estado() -> Value {
    json!({ "activas": activas() })
}
