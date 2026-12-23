use std::{
    collections::HashMap,
    iter::FromIterator,
    sync::{Arc, Mutex},
};

use sciter::Value;

use hbb_common::{
    allow_err,
    config::{LocalConfig, PeerConfig},
    log,
};

#[cfg(not(feature = "flutter"))]
use crate::ui_session_interface::Session;
use crate::{common::get_app_name, ipc, ui_interface::*};

mod cm;
#[cfg(feature = "inline")]
pub mod inline;
pub mod remote;

#[allow(dead_code)]
type Status = (i32, bool, i64, String);

lazy_static::lazy_static! {
    // stupid workaround for https://sciter.com/forums/topic/crash-on-latest-tis-mac-sdk-sometimes/
    static ref STUPID_VALUES: Mutex<Vec<Arc<Vec<Value>>>> = Default::default();
}

#[cfg(not(feature = "flutter"))]
lazy_static::lazy_static! {
    pub static ref CUR_SESSION: Arc<Mutex<Option<Session<remote::SciterHandler>>>> = Default::default();
}

struct UIHostHandler;

pub fn start(args: &mut [String]) {
    // abcDesk: aviso de conexión de soporte (ventana suelta, sin ícono en el Dock).
    let aviso = args.first().map(|a| a == "--abc-aviso-soporte").unwrap_or(false);
    #[cfg(target_os = "macos")]
    if !aviso {
        crate::platform::delegate::show_dock();
    } else {
        // Sin ícono en el Dock, pero al frente de las demás aplicaciones.
        crate::platform::macos::hide_dock();
        unsafe {
            use cocoa::appkit::NSApp;
            use objc::{msg_send, sel, sel_impl};
            let _: () = msg_send![NSApp(), activateIgnoringOtherApps: cocoa::base::YES];
        }
    }
    #[cfg(all(target_os = "linux", feature = "inline"))]
    {
        let app_dir = std::env::var("APPDIR").unwrap_or("".to_string());
        let mut so_path = "/usr/share/rustdesk/libsciter-gtk.so".to_owned();
        for (prefix, dir) in [
            ("", "/usr"),
            ("", "/app"),
            (&app_dir, "/usr"),
            (&app_dir, "/app"),
        ]
        .iter()
        {
            let path = format!("{prefix}{dir}/share/rustdesk/libsciter-gtk.so");
            if std::path::Path::new(&path).exists() {
                so_path = path;
                break;
            }
        }
        sciter::set_library(&so_path).ok();
    }
    #[cfg(windows)]
    // Check if there is a sciter.dll nearby.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sciter_dll_path = parent.join("sciter.dll");
            if sciter_dll_path.exists() {
                // Try to set the sciter dll.
                let p = sciter_dll_path.to_string_lossy().to_string();
                log::debug!("Found dll:{}, \n {:?}", p, sciter::set_library(&p));
            }
        }
    }
    // https://github.com/c-smile/sciter-sdk/blob/master/include/sciter-x-types.h
    // https://github.com/rustdesk/rustdesk/issues/132#issuecomment-886069737
    #[cfg(windows)]
    allow_err!(sciter::set_options(sciter::RuntimeOptions::GfxLayer(
        sciter::GFX_LAYER::WARP
    )));
    use sciter::SCRIPT_RUNTIME_FEATURES::*;
    allow_err!(sciter::set_options(sciter::RuntimeOptions::ScriptFeatures(
        ALLOW_FILE_IO as u8 | ALLOW_SOCKET_IO as u8 | ALLOW_EVAL as u8 | ALLOW_SYSINFO as u8
    )));
    let mut frame = sciter::WindowBuilder::main_window().create();
    #[cfg(windows)]
    allow_err!(sciter::set_options(sciter::RuntimeOptions::UxTheming(true)));
    frame.set_title(&crate::get_display_name());
    #[cfg(target_os = "macos")]
    if !aviso {
        crate::platform::delegate::make_menubar(frame.get_host(), args.is_empty());
    }
    #[cfg(windows)]
    crate::platform::try_set_window_foreground(frame.get_hwnd() as _);
    let page;
    if args.len() > 1 && args[0] == "--play" {
        args[0] = "--connect".to_owned();
        let path: std::path::PathBuf = (&args[1]).into();
        let id = path
            .file_stem()
            .map(|p| p.to_str().unwrap_or(""))
            .unwrap_or("")
            .to_owned();
        args[1] = id;
    }
    if args.is_empty() {
        std::thread::spawn(move || check_zombie());
        crate::common::check_software_update();
        frame.event_handler(UI {});
        frame.sciter_handler(UIHostHandler {});
        page = "index.html";
        // Start pulse audio local server.
        #[cfg(target_os = "linux")]
        std::thread::spawn(crate::ipc::start_pa);
    } else if aviso {
        page = "abc_aviso.html";
        // La ventana se cierra sola a los 5 s (o con OK); el proceso termina poco después aunque el bucle siga.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(6500));
            std::process::exit(0);
        });
    } else if args[0] == "--install" {
        frame.event_handler(UI {});
        frame.sciter_handler(UIHostHandler {});
        page = "install.html";
    } else if args[0] == "--cm" {
        frame.register_behavior("connection-manager", move || {
            Box::new(cm::SciterConnectionManager::new())
        });
        page = "cm.html";
        *cm::HIDE_CM.lock().unwrap() = crate::ipc::get_config("hide_cm")
            .ok()
            .flatten()
            .unwrap_or_default()
            == "true";
    } else if (args[0] == "--connect"
        || args[0] == "--file-transfer"
        || args[0] == "--port-forward"
        || args[0] == "--rdp")
        && args.len() > 1
    {
        #[cfg(windows)]
        {
            let hw = frame.get_host().get_hwnd();
            crate::platform::windows::enable_lowlevel_keyboard(hw as _);
        }
        let mut iter = args.iter();
        let Some(cmd) = iter.next() else {
            log::error!("Failed to get cmd arg");
            return;
        };
        let cmd = cmd.to_owned();
        let Some(id) = iter.next() else {
            log::error!("Failed to get id arg");
            return;
        };
        let id = id.to_owned();
        let pass = iter.next().unwrap_or(&"".to_owned()).clone();
        let args: Vec<String> = iter.map(|x| x.clone()).collect();
        frame.set_title(&id);
        frame.register_behavior("native-remote", move || {
            let handler =
                remote::SciterSession::new(cmd.clone(), id.clone(), pass.clone(), args.clone());
            #[cfg(not(feature = "flutter"))]
            {
                *CUR_SESSION.lock().unwrap() = Some(handler.inner());
            }
            Box::new(handler)
        });
        page = "remote.html";
    } else {
        log::error!("Wrong command: {:?}", args);
        return;
    }
    #[cfg(feature = "inline")]
    {
        let html = if page == "index.html" {
            inline::get_index()
        } else if page == "cm.html" {
            inline::get_cm()
        } else if page == "install.html" {
            inline::get_install()
        } else if page == "abc_aviso.html" {
            inline::get_abc_aviso()
        } else {
            inline::get_remote()
        };
        frame.load_html(html.as_bytes(), Some(page));
    }
    #[cfg(not(feature = "inline"))]
    frame.load_file(&format!(
        "file://{}/src/ui/{}",
        std::env::current_dir()
            .map(|c| c.display().to_string())
            .unwrap_or("".to_owned()),
        page
    ));
    let hide_cm = *cm::HIDE_CM.lock().unwrap();
    if !args.is_empty() && args[0] == "--cm" && hide_cm {
        // run_app calls expand(show) + run_loop, we use collapse(hide) + run_loop instead to create a hidden window
        frame.collapse(true);
        frame.run_loop();
        return;
    }
    frame.run_app();
}

struct UI {}

impl UI {
    fn recent_sessions_updated(&self) -> bool {
        recent_sessions_updated()
    }

    fn get_id(&self) -> String {
        ipc::get_id()
    }

    fn temporary_password(&mut self) -> String {
        temporary_password()
    }

    fn update_temporary_password(&self) {
        update_temporary_password()
    }

    fn set_permanent_password(&self, password: String) {
        let _ = set_permanent_password_with_result(password);
    }

    fn is_local_permanent_password_set(&self) -> bool {
        is_local_permanent_password_set()
    }

    fn is_permanent_password_set(&self) -> bool {
        is_permanent_password_set()
    }

    fn get_remote_id(&mut self) -> String {
        LocalConfig::get_remote_id()
    }

    fn set_remote_id(&mut self, id: String) {
        LocalConfig::set_remote_id(&id);
    }

    fn goto_install(&mut self) {
        goto_install();
    }

    fn install_me(&mut self, _options: String, _path: String) {
        install_me(_options, _path, false, false);
    }

    fn update_me(&self, _path: String) {
        update_me(_path);
    }

    fn run_without_install(&self) {
        run_without_install();
    }

    fn show_run_without_install(&self) -> bool {
        show_run_without_install()
    }

    fn get_license(&self) -> String {
        get_license()
    }

    fn get_option(&self, key: String) -> String {
        get_option(key)
    }

    fn get_local_option(&self, key: String) -> String {
        get_local_option(key)
    }

    fn set_local_option(&self, key: String, value: String) {
        set_local_option(key, value);
    }

    fn peer_has_password(&self, id: String) -> bool {
        peer_has_password(id)
    }

    fn forget_password(&self, id: String) {
        forget_password(id)
    }

    fn get_peer_option(&self, id: String, name: String) -> String {
        get_peer_option(id, name)
    }

    fn set_peer_option(&self, id: String, name: String, value: String) {
        set_peer_option(id, name, value)
    }

    fn using_public_server(&self) -> bool {
        crate::using_public_server()
    }

    fn is_incoming_only(&self) -> bool {
        hbb_common::config::is_incoming_only()
    }

    pub fn is_outgoing_only(&self) -> bool {
        hbb_common::config::is_outgoing_only()
    }

    pub fn is_custom_client(&self) -> bool {
        crate::common::is_custom_client()
    }

    pub fn is_disable_settings(&self) -> bool {
        hbb_common::config::is_disable_settings()
    }

    pub fn is_disable_account(&self) -> bool {
        hbb_common::config::is_disable_account()
    }

    pub fn is_disable_installation(&self) -> bool {
        hbb_common::config::is_disable_installation()
    }

    pub fn is_disable_ab(&self) -> bool {
        hbb_common::config::is_disable_ab()
    }

    fn get_options(&self) -> Value {
        let hashmap: HashMap<String, String> =
            serde_json::from_str(&get_options()).unwrap_or_default();
        let mut m = Value::map();
        for (k, v) in hashmap {
            m.set_item(k, v);
        }
        m
    }

    fn test_if_valid_server(&self, host: String, test_with_proxy: bool) -> String {
        test_if_valid_server(host, test_with_proxy)
    }

    fn get_sound_inputs(&self) -> Value {
        Value::from_iter(get_sound_inputs())
    }

    fn set_options(&self, v: Value) {
        let mut m = HashMap::new();
        for (k, v) in v.items() {
            if let Some(k) = k.as_string() {
                if let Some(v) = v.as_string() {
                    if !v.is_empty() {
                        m.insert(k, v);
                    }
                }
            }
        }
        set_options(m);
    }

    fn set_option(&self, key: String, value: String) {
        set_option(key, value);
    }

    fn install_path(&mut self) -> String {
        install_path()
    }

    fn install_options(&self) -> String {
        install_options()
    }

    fn get_socks(&self) -> Value {
        Value::from_iter(get_socks())
    }

    fn set_socks(&self, proxy: String, username: String, password: String) {
        set_socks(proxy, username, password)
    }

    fn is_installed(&self) -> bool {
        is_installed()
    }

    fn get_supported_privacy_mode_impls(&self) -> String {
        serde_json::to_string(&crate::privacy_mode::get_supported_privacy_mode_impl())
            .unwrap_or_default()
    }

    fn is_root(&self) -> bool {
        is_root()
    }

    fn is_release(&self) -> bool {
        #[cfg(not(debug_assertions))]
        return true;
        #[cfg(debug_assertions)]
        return false;
    }

    fn is_share_rdp(&self) -> bool {
        is_share_rdp()
    }

    fn set_share_rdp(&self, _enable: bool) {
        set_share_rdp(_enable);
    }

    fn is_installed_lower_version(&self) -> bool {
        is_installed_lower_version()
    }

    fn closing(&mut self, x: i32, y: i32, w: i32, h: i32) {
        crate::server::input_service::fix_key_down_timeout_at_exit();
        LocalConfig::set_size(x, y, w, h);
    }

    fn get_size(&mut self) -> Value {
        let s = LocalConfig::get_size();
        let mut v = Vec::new();
        v.push(s.0);
        v.push(s.1);
        v.push(s.2);
        v.push(s.3);
        Value::from_iter(v)
    }

    fn get_mouse_time(&self) -> f64 {
        get_mouse_time()
    }

    fn check_mouse_time(&self) {
        check_mouse_time()
    }

    fn get_connect_status(&mut self) -> Value {
        let mut v = Value::array(0);
        let x = get_connect_status();
        v.push(x.status_num);
        v.push(x.key_confirmed);
        v.push(x.id);
        v
    }

    #[inline]
    fn get_peer_value(id: String, p: PeerConfig) -> Value {
        let values = vec![
            id,
            p.info.username.clone(),
            p.info.hostname.clone(),
            p.info.platform.clone(),
            p.options.get("alias").unwrap_or(&"".to_owned()).to_owned(),
        ];
        Value::from_iter(values)
    }

    fn get_peer(&self, id: String) -> Value {
        let c = get_peer(id.clone());
        Self::get_peer_value(id, c)
    }

    fn get_fav(&self) -> Value {
        Value::from_iter(get_fav())
    }

    fn store_fav(&self, fav: Value) {
        let mut tmp = vec![];
        fav.values().for_each(|v| {
            if let Some(v) = v.as_string() {
                if !v.is_empty() {
                    tmp.push(v);
                }
            }
        });
        store_fav(tmp);
    }

    fn get_recent_sessions(&mut self) -> Value {
        // to-do: limit number of recent sessions, and remove old peer file
        let peers: Vec<Value> = PeerConfig::peers(None)
            .drain(..)
            .map(|p| Self::get_peer_value(p.0, p.2))
            .collect();
        Value::from_iter(peers)
    }

    fn get_icon(&mut self) -> String {
        get_icon()
    }

    fn remove_peer(&mut self, id: String) {
        PeerConfig::remove(&id);
    }

    fn remove_discovered(&mut self, id: String) {
        remove_discovered(id);
    }

    fn send_wol(&mut self, id: String) {
        crate::lan::send_wol(id)
    }

    fn new_remote(&mut self, id: String, remote_type: String, force_relay: bool) {
        new_remote(id, remote_type, force_relay)
    }

    fn is_process_trusted(&mut self, _prompt: bool) -> bool {
        is_process_trusted(_prompt)
    }

    fn is_can_screen_recording(&mut self, _prompt: bool) -> bool {
        is_can_screen_recording(_prompt)
    }

    fn is_installed_daemon(&mut self, _prompt: bool) -> bool {
        is_installed_daemon(_prompt)
    }

    fn get_error(&mut self) -> String {
        get_error()
    }

    fn is_login_wayland(&mut self) -> bool {
        is_login_wayland()
    }

    fn current_is_wayland(&mut self) -> bool {
        current_is_wayland()
    }

    fn get_software_update_url(&self) -> String {
        crate::SOFTWARE_UPDATE_URL.lock().unwrap().clone()
    }

    fn get_new_version(&self) -> String {
        get_new_version()
    }

    fn get_version(&self) -> String {
        get_version()
    }

    fn get_fingerprint(&self) -> String {
        get_fingerprint()
    }

    fn get_app_name(&self) -> String {
        get_app_name()
    }

    /// Nombre visible (abcDesk) para los textos de la interfaz.
    fn get_display_name(&self) -> String {
        crate::get_display_name()
    }

    fn get_software_ext(&self) -> String {
        #[cfg(windows)]
        let p = "exe";
        #[cfg(target_os = "macos")]
        let p = "dmg";
        #[cfg(target_os = "linux")]
        let p = "deb";
        p.to_owned()
    }

    fn get_software_store_path(&self) -> String {
        let mut p = std::env::temp_dir();
        let name = crate::SOFTWARE_UPDATE_URL
            .lock()
            .unwrap()
            .split("/")
            .last()
            .map(|x| x.to_owned())
            .unwrap_or(crate::get_app_name());
        p.push(name);
        format!("{}.{}", p.to_string_lossy(), self.get_software_ext())
    }

    fn create_shortcut(&self, _id: String) {
        #[cfg(windows)]
        create_shortcut(_id)
    }

    fn discover(&self) {
        std::thread::spawn(move || {
            allow_err!(crate::lan::discover());
        });
    }

    fn get_lan_peers(&self) -> String {
        // let peers = get_lan_peers()
        //     .into_iter()
        //     .map(|mut peer| {
        //         (
        //             peer.remove("id").unwrap_or_default(),
        //             peer.remove("username").unwrap_or_default(),
        //             peer.remove("hostname").unwrap_or_default(),
        //             peer.remove("platform").unwrap_or_default(),
        //         )
        //     })
        //     .collect::<Vec<(String, String, String, String)>>();
        serde_json::to_string(&get_lan_peers()).unwrap_or_default()
    }

    fn get_uuid(&self) -> String {
        get_uuid()
    }

    fn open_url(&self, url: String) {
        #[cfg(windows)]
        let p = "explorer";
        #[cfg(target_os = "macos")]
        let p = "open";
        #[cfg(target_os = "linux")]
        let p = if std::path::Path::new("/usr/bin/firefox").exists() {
            "firefox"
        } else {
            "xdg-open"
        };
        allow_err!(std::process::Command::new(p).arg(url).spawn());
    }

    fn change_id(&self, id: String) {
        reset_async_job_status();
        let old_id = self.get_id();
        change_id_shared(id, old_id);
    }

    fn http_request(&self, url: String, method: String, body: Option<String>, header: String) {
        http_request(url, method, body, header)
    }

    fn post_request(&self, url: String, body: String, header: String) {
        post_request(url, body, header)
    }

    fn is_ok_change_id(&self) -> bool {
        hbb_common::machine_uid::get().is_ok()
    }

    fn get_async_job_status(&self) -> String {
        get_async_job_status()
    }

    /// Clave de administrador de abcDesk (ver `abc_soporte`).
    fn abc_verificar_clave(&self, clave: String) {
        crate::abc_soporte::iniciar_verificacion(clave)
    }

    /// Datos del dispositivo (JSON) para la lista de la ventana principal (ver `abc_equipo`).
    fn abc_datos_equipo(&self) -> String {
        crate::abc_equipo::datos_json()
    }

    /// Copia un dato de la lista al portapapeles.
    fn abc_copiar(&self, texto: String) -> bool {
        match arboard::Clipboard::new().and_then(|mut c| c.set_text(texto)) {
            Ok(_) => true,
            Err(e) => {
                log::warn!("abc: no se pudo copiar al portapapeles: {e}");
                false
            }
        }
    }

    /// ¿La ventana se abrió desde «Salir…» del ícono de la barra?
    fn abc_modo_salir(&self) -> bool {
        crate::abc_cierre::MODO_SALIR.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clave de cierre definida en el servidor: «OK», «MAL», «ESPERA» o «SIN_CLAVE».
    fn abc_verificar_cierre(&self, clave: String) -> String {
        crate::abc_cierre::verificar(&clave)
    }

    /// Cierra abcDesk por completo (servicio, ícono de la barra y ventanas).
    fn abc_salir_completo(&self) {
        crate::abc_cierre::salir_completo();
    }

    /// Al abrir la ventana: si abcDesk se había cerrado con la clave, se reanuda el servicio.
    fn abc_al_iniciar(&self) {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            crate::abc_cierre::reanudar_si_cerrado();
        });
    }

    /// Periféricos detectados en este equipo (JSON) y detección inmediata.
    fn abc_perifericos(&self) -> String {
        crate::abc_perifericos::datos_ui_json()
    }

    fn abc_detectar_perifericos(&self) {
        crate::abc_perifericos::detectar_ui(true);
    }

    fn abc_estado_clave(&self) -> String {
        crate::abc_soporte::resultado()
    }

    fn get_http_status(&self, url: String) -> Option<String> {
        get_async_http_status(url)
    }

    fn t(&self, name: String) -> String {
        crate::client::translate(name)
    }

    fn is_xfce(&self) -> bool {
        crate::platform::is_xfce()
    }

    fn get_api_server(&self) -> String {
        get_api_server()
    }

    fn has_hwcodec(&self) -> bool {
        has_hwcodec()
    }

    fn has_vram(&self) -> bool {
        has_vram()
    }

    fn get_langs(&self) -> String {
        get_langs()
    }

    fn video_save_directory(&self, root: bool) -> String {
        video_save_directory(root)
    }

    fn handle_relay_id(&self, id: String) -> String {
        handle_relay_id(&id).to_owned()
    }

    fn get_login_device_info(&self) -> String {
        get_login_device_info_json()
    }

    fn support_remove_wallpaper(&self) -> bool {
        support_remove_wallpaper()
    }

    fn has_valid_2fa(&self) -> bool {
        has_valid_2fa()
    }

    fn generate2fa(&self) -> String {
        generate2fa()
    }

    pub fn verify2fa(&self, code: String) -> bool {
        verify2fa(code)
    }

    fn verify_login(&self, raw: String, id: String) -> bool {
        crate::verify_login(&raw, &id)
    }

    fn generate_2fa_img_src(&self, data: String) -> String {
        let v = qrcode_generator::to_png_to_vec(data, qrcode_generator::QrCodeEcc::Low, 128)
            .unwrap_or_default();
        let s = hbb_common::sodiumoxide::base64::encode(
            v,
            hbb_common::sodiumoxide::base64::Variant::Original,
        );
        format!("data:image/png;base64,{s}")
    }

    pub fn check_hwcodec(&self) {
        check_hwcodec()
    }

    fn is_option_fixed(&self, key: String) -> bool {
        crate::ui_interface::is_option_fixed(&key)
    }

    fn get_builtin_option(&self, key: String) -> String {
        crate::ui_interface::get_builtin_option(&key)
    }

    fn is_remote_modify_enabled_by_control_permissions(&self) -> String {
        match crate::ui_interface::is_remote_modify_enabled_by_control_permissions() {
            Some(true) => "true",
            Some(false) => "false",
            None => "",
        }
        .to_string()
    }
}

impl sciter::EventHandler for UI {
    sciter::dispatch_script_call! {
        fn t(String);
        fn get_api_server();
        fn is_xfce();
        fn using_public_server();
        fn is_custom_client();
        fn is_outgoing_only();
        fn is_incoming_only();
        fn is_disable_settings();
        fn is_disable_account();
        fn is_disable_installation();
        fn is_disable_ab();
        fn get_id();
        fn temporary_password();
        fn update_temporary_password();
        fn set_permanent_password(String);
        fn is_local_permanent_password_set();
        fn is_permanent_password_set();
        fn get_remote_id();
        fn set_remote_id(String);
        fn closing(i32, i32, i32, i32);
        fn get_size();
        fn new_remote(String, String, bool);
        fn send_wol(String);
        fn remove_peer(String);
        fn remove_discovered(String);
        fn get_connect_status();
        fn get_mouse_time();
        fn check_mouse_time();
        fn get_recent_sessions();
        fn get_peer(String);
        fn get_fav();
        fn store_fav(Value);
        fn recent_sessions_updated();
        fn get_icon();
        fn install_me(String, String);
        fn is_installed();
        fn get_supported_privacy_mode_impls();
        fn is_root();
        fn is_release();
        fn set_socks(String, String, String);
        fn get_socks();
        fn is_share_rdp();
        fn set_share_rdp(bool);
        fn is_installed_lower_version();
        fn install_path();
        fn install_options();
        fn goto_install();
        fn is_process_trusted(bool);
        fn is_can_screen_recording(bool);
        fn is_installed_daemon(bool);
        fn get_error();
        fn is_login_wayland();
        fn current_is_wayland();
        fn get_options();
        fn get_option(String);
        fn get_local_option(String);
        fn set_local_option(String, String);
        fn get_peer_option(String, String);
        fn peer_has_password(String);
        fn forget_password(String);
        fn set_peer_option(String, String, String);
        fn get_license();
        fn test_if_valid_server(String, bool);
        fn get_sound_inputs();
        fn set_options(Value);
        fn set_option(String, String);
        fn get_software_update_url();
        fn get_new_version();
        fn get_version();
        fn get_fingerprint();
        fn update_me(String);
        fn show_run_without_install();
        fn run_without_install();
        fn get_app_name();
        fn get_display_name();
        fn get_software_store_path();
        fn get_software_ext();
        fn open_url(String);
        fn change_id(String);
        fn get_async_job_status();
        fn abc_verificar_clave(String);
        fn abc_estado_clave();
        fn abc_perifericos();
        fn abc_detectar_perifericos();
        fn abc_modo_salir();
        fn abc_verificar_cierre(String);
        fn abc_salir_completo();
        fn abc_al_iniciar();
        fn abc_datos_equipo();
        fn abc_copiar(String);
        fn post_request(String, String, String);
        fn is_ok_change_id();
        fn create_shortcut(String);
        fn discover();
        fn get_lan_peers();
        fn get_uuid();
        fn has_hwcodec();
        fn has_vram();
        fn get_langs();
        fn video_save_directory(bool);
        fn handle_relay_id(String);
        fn get_login_device_info();
        fn support_remove_wallpaper();
        fn has_valid_2fa();
        fn generate2fa();
        fn generate_2fa_img_src(String);
        fn verify2fa(String);
        fn check_hwcodec();
        fn verify_login(String, String);
        fn is_option_fixed(String);
        fn get_builtin_option(String);
        fn is_remote_modify_enabled_by_control_permissions();
    }
}

impl sciter::host::HostHandler for UIHostHandler {
    fn on_graphics_critical_failure(&mut self) {
        log::error!("Critical rendering error: e.g. DirectX gfx driver error. Most probably bad gfx drivers.");
    }
}

#[cfg(not(target_os = "linux"))]
fn get_sound_inputs() -> Vec<String> {
    let mut out = Vec::new();
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    if let Ok(devices) = host.devices() {
        for device in devices {
            if device.default_input_config().is_err() {
                continue;
            }
            if let Ok(name) = device.name() {
                out.push(name);
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn get_sound_inputs() -> Vec<String> {
    crate::platform::linux::get_pa_sources()
        .drain(..)
        .map(|x| x.1)
        .collect()
}

// sacrifice some memory
pub fn value_crash_workaround(values: &[Value]) -> Arc<Vec<Value>> {
    let persist = Arc::new(values.to_vec());
    STUPID_VALUES.lock().unwrap().push(persist.clone());
    persist
}

pub fn get_icon() -> String {
    // 128x128
    #[cfg(target_os = "macos")]
    // 128x128 on 160x160 canvas, then shrink to 128, mac looks better with padding
    {
        "data:image/png;base64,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".into()
    }
    #[cfg(not(target_os = "macos"))] // 128x128 no padding
    {
        "data:image/png;base64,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".into()
    }
}
