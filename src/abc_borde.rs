//! abcDesk: indicador de soporte remoto en el equipo controlado.
//!
//! Mientras hay una conexión remota (sesión abcDesk o escritorio web) se dibuja un borde verde de 2 px en todas las
//! pantallas, siempre encima y sin capturar el ratón. Al establecerse cada conexión, además, se abre un aviso
//! centrado con «OK» que se cierra solo en 5 segundos (`--abc-aviso-soporte`). Lo maneja el proceso del ícono de la
//! barra, que ya sigue la cantidad de sesiones.
use hbb_common::log;

/// Grosor del borde en puntos (macOS) o píxeles (Windows).
pub const GROSOR: f64 = 2.0;
/// Verde abcDesk (emerald 500): #10B981.
pub const VERDE: (u8, u8, u8) = (0x10, 0xB9, 0x81);

/// Llamado con la cantidad de conexiones remotas cada vez que cambia (desde el hilo principal en macOS).
pub fn sesiones(antes: usize, ahora: usize) {
    if ahora > antes {
        // Nueva conexión: aviso centrado (proceso aparte, con la interfaz de abcDesk).
        if let Err(e) = crate::run_me(vec!["--abc-aviso-soporte"]) {
            log::warn!("abc: no se pudo mostrar el aviso de soporte: {e}");
        }
    }
    if ahora > 0 && antes == 0 {
        log::info!("abc: conexión remota activa: se muestra el borde verde");
        mostrar();
    } else if ahora == 0 && antes > 0 {
        log::info!("abc: sin conexiones remotas: se quita el borde verde");
        ocultar();
    }
}

/// `--abc-borde-prueba [segundos]`: muestra el borde verde y el aviso sin una conexión real (para soporte y pruebas).
pub fn prueba(segundos: u64) {
    log::info!("abc: prueba del indicador de soporte ({segundos} s)");
    crate::run_me(vec!["--abc-aviso-soporte"]).ok();
    #[cfg(target_os = "macos")]
    unsafe {
        use cocoa::appkit::{NSApp, NSApplication, NSApplicationActivationPolicy};
        use objc::{class, msg_send, sel, sel_impl};
        let app = NSApp();
        app.setActivationPolicy_(NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory);
        mostrar();
        let fin: cocoa::base::id = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: segundos as f64];
        let bucle: cocoa::base::id = msg_send![class!(NSRunLoop), currentRunLoop];
        let _: () = msg_send![bucle, runUntilDate: fin];
        ocultar();
    }
    #[cfg(not(target_os = "macos"))]
    {
        mostrar();
        std::thread::sleep(std::time::Duration::from_secs(segundos));
        ocultar();
    }
}

#[cfg(target_os = "macos")]
pub use mac::{mostrar, ocultar};
#[cfg(windows)]
pub use win::{mostrar, ocultar};
#[cfg(not(any(target_os = "macos", windows)))]
pub fn mostrar() {}
#[cfg(not(any(target_os = "macos", windows)))]
pub fn ocultar() {}

#[cfg(target_os = "macos")]
mod mac {
    use super::{GROSOR, VERDE};
    use cocoa::base::{id, nil, NO, YES};
    use cocoa::foundation::{NSPoint, NSRect, NSSize};
    use objc::{class, msg_send, sel, sel_impl};
    use std::cell::RefCell;

    thread_local! {
        /// Ventanas del borde y los marcos con que se crearon (se reutilizan mientras las pantallas no cambien; en
        /// el hilo principal, el de la barra de menús).
        static VENTANAS: RefCell<Vec<(id, (f64, f64, f64, f64))>> = RefCell::new(Vec::new());
    }

    unsafe fn franja(r: NSRect) -> id {
        // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2.
        let w: id = msg_send![class!(NSWindow), alloc];
        let w: id = msg_send![w, initWithContentRect: r styleMask: 0u64 backing: 2u64 defer: NO];
        let _: () = msg_send![w, setReleasedWhenClosed: NO];
        let (r8, g8, b8) = VERDE;
        let color: id = msg_send![class!(NSColor), colorWithSRGBRed: r8 as f64 / 255.0 green: g8 as f64 / 255.0 blue: b8 as f64 / 255.0 alpha: 1.0f64];
        let _: () = msg_send![w, setBackgroundColor: color];
        let _: () = msg_send![w, setOpaque: YES];
        let _: () = msg_send![w, setHasShadow: NO];
        // Por encima de todo, incluso de la barra de menús y el Dock (NSScreenSaverWindowLevel = 1000).
        let _: () = msg_send![w, setLevel: 1000i64];
        let _: () = msg_send![w, setIgnoresMouseEvents: YES];
        // En todos los escritorios, también sobre apps a pantalla completa, y fuera de Cmd+Tab / Exposé:
        // canJoinAllSpaces (1) | stationary (16) | ignoresCycle (64) | fullScreenAuxiliary (256).
        let _: () = msg_send![w, setCollectionBehavior: (1u64 | 16 | 64 | 256)];
        let _: () = msg_send![w, orderFrontRegardless];
        w
    }

    /// Franjas (x, y, ancho, alto) de todas las pantallas.
    unsafe fn franjas() -> Vec<(f64, f64, f64, f64)> {
        let pantallas: id = msg_send![class!(NSScreen), screens];
        let n: usize = msg_send![pantallas, count];
        let mut v = Vec::new();
        for i in 0..n {
            let s: id = msg_send![pantallas, objectAtIndex: i];
            let f: NSRect = msg_send![s, frame];
            let (x, y, w, h, g) = (f.origin.x, f.origin.y, f.size.width, f.size.height, GROSOR);
            v.extend([(x, y, w, g), (x, y + h - g, w, g), (x, y, g, h), (x + w - g, y, g, h)]);
        }
        v
    }

    pub fn mostrar() {
        unsafe {
            let marcos = franjas();
            VENTANAS.with(|v| {
                let mut v = v.borrow_mut();
                let iguales = v.len() == marcos.len() && v.iter().zip(&marcos).all(|((_, a), b)| a == b);
                if !iguales {
                    // Cambiaron las pantallas: se descartan las ventanas anteriores y se crean de nuevo.
                    for (w, _) in v.drain(..) {
                        let _: () = msg_send![w, orderOut: nil];
                        let _: () = msg_send![w, close];
                        let _: () = msg_send![w, release];
                    }
                    for &(x, y, w, h) in &marcos {
                        v.push((franja(NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))), (x, y, w, h)));
                    }
                } else {
                    for (w, _) in v.iter() {
                        let _: () = msg_send![*w, orderFrontRegardless];
                    }
                }
            });
        }
    }

    pub fn ocultar() {
        VENTANAS.with(|v| {
            for (w, _) in v.borrow().iter() {
                if *w != nil {
                    unsafe {
                        let _: () = msg_send![*w, orderOut: nil];
                    }
                }
            }
        });
    }
}

#[cfg(windows)]
mod win {
    use super::{GROSOR, VERDE};
    use std::sync::Mutex;
    use winapi::shared::minwindef::{BOOL, LPARAM, LRESULT, TRUE, UINT, WPARAM};
    use winapi::shared::windef::{HDC, HMONITOR, HWND, LPRECT, RECT};
    use winapi::um::libloaderapi::GetModuleHandleW;
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    use winapi::um::wingdi::{CreateSolidBrush, RGB};
    use winapi::um::winuser::*;

    /// Hilo con las ventanas del borde y su bucle de mensajes (se detiene con WM_QUIT).
    static HILO: Mutex<Option<u32>> = Mutex::new(None);

    fn ancho(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn proc_ventana(h: HWND, m: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
        if m == WM_NCHITTEST {
            // Los clics pasan a la ventana de abajo.
            return HTTRANSPARENT as LRESULT;
        }
        DefWindowProcW(h, m, w, l)
    }

    unsafe extern "system" fn por_monitor(_: HMONITOR, _: HDC, r: LPRECT, datos: LPARAM) -> BOOL {
        let v = &mut *(datos as *mut Vec<RECT>);
        v.push(*r);
        TRUE
    }

    pub fn mostrar() {
        ocultar();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let clase = ancho("abcDeskBordeSoporte");
            let (r, g, b) = VERDE;
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(proc_ventana),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: inst,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: CreateSolidBrush(RGB(r, g, b)),
                lpszMenuName: std::ptr::null(),
                lpszClassName: clase.as_ptr(),
            };
            // Si ya estaba registrada (segunda vez), RegisterClassW falla y se usa la existente.
            RegisterClassW(&wc);
            let mut monitores: Vec<RECT> = Vec::new();
            EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(por_monitor), &mut monitores as *mut _ as LPARAM);
            let gr = GROSOR as i32;
            let mut ventanas: Vec<HWND> = Vec::new();
            for m in &monitores {
                let (x, y, w, h) = (m.left, m.top, m.right - m.left, m.bottom - m.top);
                for (vx, vy, vw, vh) in [(x, y, w, gr), (x, y + h - gr, w, gr), (x, y, gr, h), (x + w - gr, y, gr, h)] {
                    let hw = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                        clase.as_ptr(),
                        clase.as_ptr(),
                        WS_POPUP,
                        vx,
                        vy,
                        vw,
                        vh,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        inst,
                        std::ptr::null_mut(),
                    );
                    if !hw.is_null() {
                        SetLayeredWindowAttributes(hw, 0, 255, LWA_ALPHA);
                        ShowWindow(hw, SW_SHOWNOACTIVATE);
                        SetWindowPos(hw, HWND_TOPMOST, vx, vy, vw, vh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                        ventanas.push(hw);
                    }
                }
            }
            tx.send(GetCurrentThreadId()).ok();
            // Cada 2 s se reafirma «encima de todo» (otra app topmost podría taparlo).
            SetTimer(std::ptr::null_mut(), 1, 2000, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_TIMER {
                    for &hw in &ventanas {
                        SetWindowPos(hw, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            for hw in ventanas {
                DestroyWindow(hw);
            }
        });
        if let Ok(tid) = rx.recv_timeout(std::time::Duration::from_secs(5)) {
            *HILO.lock().unwrap() = Some(tid);
        }
    }

    pub fn ocultar() {
        if let Some(tid) = HILO.lock().unwrap().take() {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}
