use luodesk_protocol::{PairedDevice, PairingSessionInfo, StateSnapshot, TransportStatus};
use luodesk_server::{AppServerHandle, ServerConfig, start_server};
use qrcode::{QrCode, render::svg};
use serde::Serialize;
use std::{
    collections::VecDeque,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex as StdMutex},
};
use tauri::{
    AppHandle, Manager, State, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tokio::sync::Mutex;

const RUN_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_REG_NAME: &str = "LuoDesk";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn silent_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

struct DesktopInner {
    handle: Option<AppServerHandle>,
    bind: String,
    port: u16,
    usb_only: bool,
    static_dir: Option<PathBuf>,
    db_path: String,
}

#[derive(Clone)]
struct DesktopState {
    inner: Arc<Mutex<DesktopInner>>,
    logs: Arc<StdMutex<VecDeque<String>>>,
}

impl DesktopState {
    fn log(&self, message: impl AsRef<str>) {
        if let Ok(mut guard) = self.logs.lock() {
            if guard.len() >= 200 {
                guard.pop_front();
            }
            guard.push_back(message.as_ref().to_string());
        }
    }

    fn recent_logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatusResponse {
    running: bool,
    bind: String,
    port: u16,
    usb_only: bool,
    autostart_enabled: bool,
    uptime_seconds: u64,
    snapshot: Option<StateSnapshot>,
    transports: Option<TransportStatus>,
    devices: Vec<PairedDevice>,
    logs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PairingWithQrResponse {
    #[serde(flatten)]
    session: PairingSessionInfo,
    qr_svg: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerToggleResponse {
    running: bool,
    port: u16,
    bind: String,
}

fn resolve_static_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("LUODESK_STATIC_DIR") {
        let path = PathBuf::from(explicit);
        if path.join("index.html").exists() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("tablet-web"));
            candidates.push(dir.join("dist"));
            candidates.push(dir.join("../../../apps/tablet-web/dist"));
            candidates.push(dir.join("../../../../apps/tablet-web/dist"));
            candidates.push(dir.join("../../../../../apps/tablet-web/dist"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("apps/tablet-web/dist"));
        candidates.push(cwd.join("../tablet-web/dist"));
        candidates.push(cwd.join("../../tablet-web/dist"));
    }
    candidates.into_iter().find(|p| p.join("index.html").exists())
}

fn resolve_db_path() -> String {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(local_app).join("LuoDesk");
        let _ = std::fs::create_dir_all(&dir);
        return dir.join("luodesk.sqlite3").to_string_lossy().into_owned();
    }
    "luodesk.sqlite3".into()
}

fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        silent_command("reg")
            .args(["query", RUN_REG_KEY, "/v", RUN_REG_NAME])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn set_windows_autostart(enabled: bool) -> Result<bool, String> {
    #[cfg(windows)]
    {
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let value = format!("\"{}\" --silent", exe.display());
            let out = silent_command("reg")
                .args([
                    "add",
                    RUN_REG_KEY,
                    "/v",
                    RUN_REG_NAME,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &value,
                    "/f",
                ])
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(true)
        } else {
            let _ = silent_command("reg")
                .args(["delete", RUN_REG_KEY, "/v", RUN_REG_NAME, "/f"])
                .output();
            Ok(false)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(false)
    }
}

async fn boot_embedded_server(state: &DesktopState) -> Result<(), String> {
    let mut inner = state.inner.lock().await;
    if inner.handle.is_some() {
        return Ok(());
    }
    let cfg = ServerConfig {
        bind: inner.bind.clone(),
        port: inner.port,
        static_dir: inner.static_dir.clone(),
        db_path: inner.db_path.clone(),
        no_adapters: false,
    };
    let handle = start_server(cfg).await.map_err(|e| e.message)?;
    let addr = handle.address;
    inner.handle = Some(handle);
    state.log(format!(
        "内嵌 LuoDesk Server 已启动，监听 {addr}（静态资源: {}）",
        inner
            .static_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "未发现 dist".into())
    ));
    Ok(())
}

#[tauri::command]
async fn get_desktop_status(state: State<'_, DesktopState>) -> Result<DesktopStatusResponse, String> {
    let (running, bind, port, usb_only, app_state) = {
        let inner = state.inner.lock().await;
        (
            inner.handle.is_some(),
            inner.bind.clone(),
            inner.port,
            inner.usb_only,
            inner.handle.as_ref().map(|h| h.state.clone()),
        )
    };
    let (uptime_seconds, snapshot, transports, devices) = if let Some(s) = app_state {
        let snap = s.store.snapshot();
        let tr = s.transports.probe().await;
        let devs = s.storage.list_devices().await.unwrap_or_default();
        (s.uptime_seconds(), Some(snap), Some(tr), devs)
    } else {
        (0, None, None, Vec::new())
    };
    Ok(DesktopStatusResponse {
        running,
        bind,
        port,
        usb_only,
        autostart_enabled: is_autostart_enabled(),
        uptime_seconds,
        snapshot,
        transports,
        devices,
        logs: state.recent_logs(),
    })
}

#[tauri::command]
async fn open_tablet_preview(state: State<'_, DesktopState>) -> Result<String, String> {
    let url = {
        let inner = state.inner.lock().await;
        let handle = inner.handle.as_ref().ok_or("请先启动本地服务")?;
        if !inner
            .static_dir
            .as_ref()
            .is_some_and(|dir| dir.join("index.html").is_file())
        {
            return Err("未找到平板网页，请检查程序旁的 tablet-web 目录".into());
        }
        format!("http://127.0.0.1:{}/", handle.address.port())
    };
    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::{HSTRING, w},
        };
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(url.as_str()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            return Err(format!(
                "默认浏览器启动失败（{}），请手动打开 {url}",
                result.0 as isize
            ));
        }
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        Command::new(opener)
            .arg(&url)
            .spawn()
            .map_err(|e| format!("{e}，请手动打开 {url}"))?;
    }
    state.log(format!("已请求默认浏览器打开 {url}"));
    Ok(url)
}

#[tauri::command]
async fn create_pairing_session(
    state: State<'_, DesktopState>,
) -> Result<PairingWithQrResponse, String> {
    let app_state = {
        let inner = state.inner.lock().await;
        inner
            .handle
            .as_ref()
            .map(|h| h.state.clone())
            .ok_or_else(|| "本地服务未运行".to_string())?
    };
    let session = app_state.create_pairing_session().await;
    let qr_svg = QrCode::new(session.qr_payload.as_bytes())
        .map(|code| {
            code.render::<svg::Color<'_>>()
                .min_dimensions(156, 156)
                .dark_color(svg::Color("#091929"))
                .light_color(svg::Color("#ffffff"))
                .build()
        })
        .unwrap_or_else(|_| String::new());
    state.log(format!(
        "已生成一次性配对码（首选通道: {:?}）",
        session.preferred_transport
    ));
    Ok(PairingWithQrResponse { session, qr_svg })
}

#[tauri::command]
async fn bind_usb_adb(state: State<'_, DesktopState>) -> Result<TransportStatus, String> {
    let app_state = {
        let inner = state.inner.lock().await;
        inner
            .handle
            .as_ref()
            .map(|h| h.state.clone())
            .ok_or_else(|| "本地服务未运行".to_string())?
    };
    let status = app_state
        .transports
        .bind_usb_adb_reverse()
        .await
        .map_err(|e| e.message)?;
    state.log(format!(
        "USB ADB 绑定检查：adbAvailable={}, reverseActive={}, devices={:?}",
        status.adb_available, status.adb_reverse_active, status.adb_devices
    ));
    Ok(status)
}

#[tauri::command]
async fn revoke_device(state: State<'_, DesktopState>, device_id: String) -> Result<bool, String> {
    let app_state = {
        let inner = state.inner.lock().await;
        inner
            .handle
            .as_ref()
            .map(|h| h.state.clone())
            .ok_or_else(|| "本地服务未运行".to_string())?
    };
    let ok = app_state
        .revoke_device(&device_id)
        .await
        .map_err(|e| e.message)?;
    state.log(format!("已撤销平板设备授权: {device_id} (ok={ok})"));
    Ok(ok)
}

#[tauri::command]
async fn start_server_cmd(state: State<'_, DesktopState>) -> Result<ServerToggleResponse, String> {
    boot_embedded_server(&state).await?;
    let inner = state.inner.lock().await;
    Ok(ServerToggleResponse {
        running: inner.handle.is_some(),
        port: inner.port,
        bind: inner.bind.clone(),
    })
}

#[tauri::command]
async fn stop_server_cmd(state: State<'_, DesktopState>) -> Result<ServerToggleResponse, String> {
    let handle = {
        let mut inner = state.inner.lock().await;
        inner.handle.take()
    };
    if let Some(h) = handle {
        let _ = h.shutdown().await;
        state.log("本地 LuoDesk Server 已停止");
    }
    let inner = state.inner.lock().await;
    Ok(ServerToggleResponse {
        running: false,
        port: inner.port,
        bind: inner.bind.clone(),
    })
}

#[tauri::command]
async fn update_network_config(
    state: State<'_, DesktopState>,
    port: u16,
    usb_only: bool,
) -> Result<ServerToggleResponse, String> {
    let old = {
        let mut inner = state.inner.lock().await;
        inner.port = port;
        inner.usb_only = usb_only;
        inner.bind = if usb_only {
            "127.0.0.1".into()
        } else {
            "0.0.0.0".into()
        };
        inner.handle.take()
    };
    if let Some(h) = old {
        let _ = h.shutdown().await;
    }
    boot_embedded_server(&state).await?;
    let inner = state.inner.lock().await;
    Ok(ServerToggleResponse {
        running: inner.handle.is_some(),
        port: inner.port,
        bind: inner.bind.clone(),
    })
}

#[tauri::command]
fn set_autostart(state: State<'_, DesktopState>, enabled: bool) -> Result<bool, String> {
    let res = set_windows_autostart(enabled)?;
    state.log(format!("Windows 开机自启动已更新: {res}"));
    Ok(res)
}

fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

pub fn run() {
    let desktop_state = DesktopState {
        inner: Arc::new(Mutex::new(DesktopInner {
            handle: None,
            bind: "127.0.0.1".into(),
            port: 17890,
            usb_only: true,
            static_dir: resolve_static_dir(),
            db_path: resolve_db_path(),
        })),
        logs: Arc::new(StdMutex::new(VecDeque::new())),
    };
    desktop_state.log("LuoDesk Windows 桌面管理端启动中...");

    let boot_state = desktop_state.clone();
    tauri::Builder::default()
        .manage(desktop_state)
        .setup(move |app| {
            let show_item = MenuItem::with_id(app, "show", "打开 LuoDesk 管理端", true, None::<&str>)?;
            let usb_item = MenuItem::with_id(app, "usb_bind", "一键 USB ADB 绑定", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 LuoDesk", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &usb_item, &quit_item])?;

            let tray_state = boot_state.clone();
            let mut tray_builder = TrayIconBuilder::with_id("luodesk-tray")
                .tooltip("LuoDesk · AI Agent 智能桌面中枢")
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "usb_bind" => {
                        let st = tray_state.clone();
                        tauri::async_runtime::spawn(async move {
                            let app_state = {
                                let inner = st.inner.lock().await;
                                inner.handle.as_ref().map(|h| h.state.clone())
                            };
                            if let Some(s) = app_state {
                                let _ = s.transports.bind_usb_adb_reverse().await;
                                st.log("已通过托盘触发 USB ADB 反向端口绑定");
                            }
                        });
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            tray_builder.build(app)?;

            let start_silent = std::env::args().any(|a| a == "--silent" || a == "--minimized");
            if !start_silent {
                show_main_window(app.handle());
            } else {
                boot_state.log("已按静默模式启动（最小化至系统托盘，双击/左键托盘图标可打开面板）");
            }

            let startup = boot_state.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(err) = boot_embedded_server(&startup).await {
                    startup.log(format!("启动内嵌服务失败: {err}"));
                    return;
                }
                // Silent USB ADB hot-plug auto-binder (zero network interface impact)
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(4));
                loop {
                    tick.tick().await;
                    let app_state = {
                        let inner = startup.inner.lock().await;
                        inner.handle.as_ref().map(|h| h.state.clone())
                    };
                    if let Some(s) = app_state {
                        if let Some(devices) = s.transports.auto_bind_if_needed().await {
                            startup.log(format!(
                                "检测到有线 USB 平板，已自动建立 ADB 直连转发 ({:?} -> http://127.0.0.1:{})",
                                devices, s.transports.port
                            ));
                        }
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_desktop_status,
            open_tablet_preview,
            create_pairing_session,
            bind_usb_adb,
            revoke_device,
            start_server_cmd,
            stop_server_cmd,
            update_network_config,
            set_autostart
        ])
        .run(tauri::generate_context!())
        .expect("error while running LuoDesk Tauri application");
}
