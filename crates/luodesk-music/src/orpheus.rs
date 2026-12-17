//! Native CloudMusic webcmd transport, with an owned, bounded window guard.
use luodesk_protocol::{MusicAction, MusicPlayMode, PlaybackState};

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as usize;
        let b = chunk.get(1).copied().unwrap_or(0) as usize;
        let c = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(ALPHABET[a >> 2] as char);
        out.push(ALPHABET[((a & 3) << 4) | (b >> 4)] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((b & 15) << 2) | (c >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[c & 63] as char
        } else {
            '='
        });
    }
    out
}

fn transport_json(action: MusicAction, state: PlaybackState) -> Option<&'static str> {
    let action = match (action, state) {
        (MusicAction::Toggle, PlaybackState::Playing) => MusicAction::Pause,
        (MusicAction::Toggle, _) => MusicAction::Play,
        (action, _) => action,
    };
    match action {
        MusicAction::Play => Some(r#"{"cmd":"resume"}"#),
        MusicAction::Pause => Some(r#"{"cmd":"pause"}"#),
        MusicAction::Next => Some(r#"{"cmd":"next"}"#),
        MusicAction::Previous => Some(r#"{"cmd":"previous"}"#),
        _ => None,
    }
}

fn seek_json(position_ms: u64) -> String {
    format!(
        "{{\"cmd\":\"seek\",\"value\":{}.{:03}}}",
        position_ms / 1000,
        position_ms % 1000
    )
}

fn mode_json(mode: MusicPlayMode) -> String {
    let value = match mode {
        MusicPlayMode::Order => "order",
        MusicPlayMode::ListLoop => "cycle",
        MusicPlayMode::SingleLoop => "single",
        MusicPlayMode::Shuffle => "random",
    };
    format!(r#"{{"cmd":"mode","value":"{value}"}}"#)
}

fn track_json(song_id: u64) -> String {
    format!(r#"{{"cmd":"play","type":"song","id":"{song_id}"}}"#)
}

fn track_commands(song_id: u64, restart: bool) -> Vec<(u64, String)> {
    let mut commands = vec![(0, track_json(song_id))];
    if restart {
        // Let the client load the queue, then seek before resuming at end-of-track.
        commands.push((420, r#"{"cmd":"seek","value":0}"#.into()));
        commands.push((160, r#"{"cmd":"resume"}"#.into()));
    }
    commands
}

fn command_uri(json: &str) -> String {
    format!("orpheus://{}", base64(json.as_bytes()))
}

#[cfg(windows)]
pub use native::{
    ensure_running, play_track, player_started_ms, seek, send_like_shortcut, set_play_mode,
    transport,
};

#[cfg(windows)]
mod native {
    use super::{MusicPlayMode, command_uri, mode_json, seek_json, track_commands};
    use crate::error;
    use luodesk_protocol::ApiResult;
    use std::{
        os::windows::{ffi::OsStringExt, process::CommandExt},
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{BOOL, COLORREF, CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT},
            Graphics::{
                Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
                Gdi::{
                    CreateRectRgn, DeleteObject, GetWindowRgn, GetWindowRgnBox, HRGN, NULLREGION,
                    RGN_ERROR, SetWindowRgn,
                },
            },
            Media::{timeBeginPeriod, timeEndPeriod},
            System::{
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                    TH32CS_SNAPPROCESS,
                },
                Threading::{
                    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
                    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
                },
            },
            UI::{
                Input::KeyboardAndMouse::{
                    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
                    SendInput, VK_CONTROL, VK_L, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
                },
                Shell::ShellExecuteW,
                WindowsAndMessaging::*,
            },
        },
        core::{PCWSTR, PWSTR, w},
    };

    static GUARD_GEN: AtomicU64 = AtomicU64::new(0);
    static GUARD: Mutex<Option<Guard>> = Mutex::new(None);
    const FAST_MS: u64 = 4200;
    const LATE_MS: u64 = 8200;

    // Windows only grants this lock to the foreground process. Background
    // servers must still mask every window when the request is denied.
    struct ForegroundLock;
    impl ForegroundLock {
        fn acquire() -> Option<Self> {
            unsafe { LockSetForegroundWindow(LSFW_LOCK) }
                .ok()
                .map(|_| Self)
        }
    }
    impl Drop for ForegroundLock {
        fn drop(&mut self) {
            let _ = unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
        }
    }

    fn guard_log(message: std::fmt::Arguments<'_>) {
        tracing::info!("{message}");
        if !tracing::dispatcher::has_been_set() {
            // The standalone server currently runs without a tracing subscriber.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{message}");
        }
    }

    struct TimerPeriod(bool);
    impl TimerPeriod {
        fn begin() -> Self {
            Self(unsafe { timeBeginPeriod(1) } == 0)
        }
    }
    impl Drop for TimerPeriod {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    timeEndPeriod(1);
                }
            }
        }
    }

    fn poll_period(elapsed_ms: u64) -> Duration {
        Duration::from_millis(if elapsed_ms < FAST_MS { 3 } else { 30 })
    }

    fn guard_expired(elapsed_ms: u64, quiet_ms: Option<u64>) -> bool {
        elapsed_ms >= 11500
            || match quiet_ms {
                Some(quiet) => elapsed_ms >= LATE_MS && quiet >= 1500,
                None => elapsed_ms >= 8500,
            }
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    #[derive(Clone)]
    struct Window {
        hwnd: usize,
        pid: u32,
        class: String,
        visible: bool,
        area: i64,
    }
    impl Window {
        fn handle(&self) -> HWND {
            HWND(self.hwnd as *mut _)
        }
        fn rank(&self) -> (u8, bool, i64) {
            (
                if self.class == "OrpheusBrowserHost" {
                    2
                } else {
                    1
                },
                self.visible,
                self.area,
            )
        }
    }
    struct WindowSearch<'a> {
        pids: &'a [u32],
        initial: bool,
        windows: Vec<Window>,
    }

    fn track_window(class: &str, width: i64, height: i64, visible: bool, initial: bool) -> bool {
        let lower = class.to_ascii_lowercase();
        if lower.contains("lyric") || lower.contains("lrc") {
            return false;
        }
        matches!(class, "OrpheusBrowserHost" | "OrpheusShadow")
            || class.starts_with("Chrome_WidgetWin")
            || (initial && width > 1 && height > 1)
            || (visible && width >= 200 && height >= 150)
    }

    fn player_windows(pids: &[u32], initial: bool) -> Vec<Window> {
        let mut search = WindowSearch {
            pids,
            initial,
            windows: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(
                Some(collect_window),
                LPARAM(std::ptr::addr_of_mut!(search) as isize),
            );
        }
        search.windows
    }

    unsafe extern "system" fn collect_window(hwnd: HWND, param: LPARAM) -> BOOL {
        let search = unsafe { &mut *(param.0 as *mut WindowSearch<'_>) };
        let mut class = [0; 256];
        let mut pid = 0;
        let mut rect = RECT::default();
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if !search.pids.contains(&pid) {
                return BOOL(1);
            }
            let len = GetClassNameW(hwnd, &mut class);
            let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
            let _ = GetWindowRect(hwnd, &mut rect);
            let width = i64::from(rect.right) - i64::from(rect.left);
            let height = i64::from(rect.bottom) - i64::from(rect.top);
            let visible = IsWindowVisible(hwnd).as_bool();
            if !track_window(&class, width, height, visible, search.initial) {
                return BOOL(1);
            }
            search.windows.push(Window {
                hwnd: hwnd.0 as usize,
                pid,
                class,
                visible,
                area: width.max(0).saturating_mul(height.max(0)),
            });
        }
        BOOL(1)
    }

    struct Located {
        pids: Vec<u32>,
        main: Option<Window>,
        windows: Vec<Window>,
        exe: Option<PathBuf>,
    }

    fn cloudmusic_processes() -> ApiResult<Vec<(u32, u32)>> {
        let snapshot =
            Handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(error)?);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut processes = Vec::new();
        let mut next = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while next.is_ok() {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..len])
                .eq_ignore_ascii_case("cloudmusic.exe")
            {
                processes.push((entry.th32ProcessID, entry.th32ParentProcessID));
            }
            next = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        if processes.is_empty() {
            return Err(error("CloudMusic is not running"));
        }
        Ok(processes)
    }

    pub fn ensure_running() -> ApiResult<()> {
        cloudmusic_processes().map(|_| ())
    }

    fn root_pid(processes: &[(u32, u32)]) -> u32 {
        processes
            .iter()
            .find(|&&(_, parent)| !processes.iter().any(|&(p, _)| p == parent))
            .map(|&(pid, _)| pid)
            .unwrap_or(processes[0].0)
    }

    pub fn player_started_ms() -> Option<i64> {
        use windows::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};
        let pid = root_pid(&cloudmusic_processes().ok()?);
        let process =
            Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
        let mut created = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(process.0, &mut created, &mut exit, &mut kernel, &mut user) }
            .ok()?;
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Some((ticks / 10_000) as i64 - 11_644_473_600_000)
    }

    fn locate() -> ApiResult<Located> {
        let processes = cloudmusic_processes()?;
        let root_pid = root_pid(&processes);
        let pids: Vec<_> = processes.iter().map(|&(pid, _)| pid).collect();
        let windows = player_windows(&pids, true);
        let main = windows
            .iter()
            .filter(|w| w.class != "OrpheusShadow")
            .max_by_key(|w| {
                (
                    w.rank(),
                    processes.iter().any(|&(pid, parent)| {
                        pid == w.pid && !processes.iter().any(|&(p, _)| p == parent)
                    }),
                )
            })
            .cloned();
        let main_pid = main.as_ref().map_or(root_pid, |w| w.pid);
        let exe = (|| {
            let process = Handle(
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, main_pid) }.ok()?,
            );
            let mut path = vec![0; 32768];
            let mut len = path.len() as u32;
            unsafe {
                QueryFullProcessImageNameW(
                    process.0,
                    PROCESS_NAME_WIN32,
                    PWSTR(path.as_mut_ptr()),
                    &mut len,
                )
            }
            .ok()?;
            Some(PathBuf::from(std::ffi::OsString::from_wide(
                &path[..len as usize],
            )))
        })()
        .or_else(|| {
            let fallback = PathBuf::from(r"C:\Program Files\NetEase\CloudMusic\cloudmusic.exe");
            fallback.is_file().then_some(fallback)
        });
        Ok(Located {
            pids,
            main,
            windows,
            exe,
        })
    }

    fn pid_of(hwnd: HWND) -> u32 {
        let mut pid = 0;
        if !hwnd.0.is_null() {
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
        }
        pid
    }

    fn frame_changed(hwnd: HWND) {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    fn ghost_style(style: u32, detach: bool) -> u32 {
        let layered = style | WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0;
        if detach {
            (layered | WS_EX_TOOLWINDOW.0) & !WS_EX_APPWINDOW.0
        } else {
            layered
        }
    }

    type LayerAttributes = (COLORREF, u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS);
    fn attributes(hwnd: HWND) -> Option<LayerAttributes> {
        let (mut color, mut alpha, mut flags) = (COLORREF(0), 255, LWA_ALPHA);
        unsafe {
            GetLayeredWindowAttributes(hwnd, Some(&mut color), Some(&mut alpha), Some(&mut flags))
                .ok()?;
        }
        Some((color, alpha, flags))
    }

    // Preserve custom shapes as well as normal rectangular windows. A successful
    // SetWindowRgn transfers ownership to the OS; otherwise we own the copy.
    struct SavedRegion(usize);
    impl SavedRegion {
        fn capture(hwnd: HWND) -> Self {
            unsafe {
                let copy = CreateRectRgn(0, 0, 0, 0);
                if !copy.is_invalid() {
                    if GetWindowRgn(hwnd, copy) != RGN_ERROR {
                        return Self(copy.0 as usize);
                    }
                    let _ = DeleteObject(copy);
                }
            }
            Self(0)
        }
        fn restore(mut self, hwnd: HWND) {
            if unsafe { SetWindowRgn(hwnd, HRGN(self.0 as *mut _), true) } != 0 {
                self.0 = 0;
            }
        }
    }
    impl Drop for SavedRegion {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = DeleteObject(HRGN(self.0 as *mut _));
                }
            }
        }
    }

    // Store handles as integers across the worker boundary and check ownership
    // before restoring a window which may have been recreated mid-command.
    struct Layer {
        hwnd: usize,
        pid: u32,
        original: Option<(u32, Option<LayerAttributes>)>,
        saved_region: Option<SavedRegion>,
        visible: bool,
        shadow: bool,
        newly_adopted: bool,
    }

    impl Layer {
        fn new(window: &Window) -> Self {
            Self {
                hwnd: window.hwnd,
                pid: window.pid,
                original: None,
                saved_region: None,
                visible: false,
                shadow: window.class == "OrpheusShadow",
                newly_adopted: true,
            }
        }
        fn handle(&self) -> HWND {
            HWND(self.hwnd as *mut _)
        }
        fn alive(&self) -> bool {
            pid_of(self.handle()) == self.pid
        }
        fn blind(&mut self) {
            let hwnd = self.handle();
            unsafe {
                if self.saved_region.is_some()
                    && GetWindowRgnBox(hwnd, &mut RECT::default()) == NULLREGION
                {
                    return;
                }
                self.saved_region
                    .get_or_insert_with(|| SavedRegion::capture(hwnd));
                let region = CreateRectRgn(0, 0, 0, 0);
                if !region.is_invalid() && SetWindowRgn(hwnd, region, true) == 0 {
                    let _ = DeleteObject(region);
                }
            }
        }
        fn ghost(&mut self, detach: bool) {
            let hwnd = self.handle();
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                self.original.get_or_insert_with(|| {
                    let original = if style & WS_EX_LAYERED.0 != 0 {
                        attributes(hwnd)
                    } else {
                        None
                    };
                    (style, original)
                });
                let target = ghost_style(style, detach);
                if target != style {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, target as i32);
                }
                if target != style
                    || !attributes(hwnd)
                        .is_some_and(|(_, alpha, flags)| alpha == 0 && flags.contains(LWA_ALPHA))
                {
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
                    frame_changed(hwnd);
                }
            }
        }
        fn unghost(&mut self) {
            if let Some((style, attrs)) = self.original.take() {
                let hwnd = self.handle();
                unsafe {
                    if let Some((color, alpha, flags)) = attrs {
                        let _ = SetLayeredWindowAttributes(hwnd, color, alpha, flags);
                    } else {
                        // Reset constant alpha before a per-pixel CEF surface
                        // resumes using UpdateLayeredWindow.
                        SetWindowLongW(hwnd, GWL_EXSTYLE, (style & !WS_EX_LAYERED.0) as i32);
                    }
                    SetWindowLongW(hwnd, GWL_EXSTYLE, style as i32);
                }
                frame_changed(hwnd);
            }
        }
        fn restore(&mut self) {
            if !self.alive() {
                return;
            }
            self.unghost();
            if let Some(region) = self.saved_region.take() {
                region.restore(self.handle());
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Policy {
        Foreground,
        Hidden,
        Background,
    }

    impl Policy {
        fn for_window(was_front: bool, hidden: bool, iconic: bool) -> Self {
            if was_front {
                Self::Foreground
            } else if hidden || iconic {
                Self::Hidden
            } else {
                Self::Background
            }
        }
        fn suppresses(self) -> bool {
            self != Self::Foreground
        }
    }

    struct Guard {
        generation: u64,
        pids: Vec<u32>,
        main: Option<usize>,
        layers: Vec<Layer>,
        policy: Policy,
        was_hidden: bool,
        was_iconic: bool,
        fg_before: usize,
        fg_pid: u32,
        z_anchor: usize,
        lock: Option<ForegroundLock>,
        user_took_over: bool,
        shell_click_at: Option<Instant>,
        pids_checked: Instant,
        started: Instant,
        popup_waves: u32,
        in_wave: bool,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            // Get every surface out of the foreground *while still masked*.
            // A deliberate shell activation is the sole early-release path.
            if self.policy.suppresses() && !self.user_took_over {
                self.adopt(&player_windows(&self.pids, false));
                self.enforce(true);
            }
            self.lock.take();
            for layer in &mut self.layers {
                layer.restore();
            }
            if self.policy == Policy::Hidden
                && self.was_iconic
                && !self.was_hidden
                && !self.user_took_over
                && let Some(main) = self
                    .layers
                    .iter()
                    .find(|l| Some(l.hwnd) == self.main && l.alive())
            {
                unsafe {
                    let _ = ShowWindow(main.handle(), SW_SHOWMINNOACTIVE);
                }
            }
            for layer in &self.layers {
                if layer.alive() {
                    unsafe {
                        stop_flash(layer.handle());
                    }
                }
            }
            guard_log(format_args!(
                "Orpheus guard end popup_waves={} user_took_over={} elapsed_ms={}",
                self.popup_waves,
                self.user_took_over,
                self.started.elapsed().as_millis()
            ));
        }
    }

    unsafe fn stop_flash(hwnd: HWND) {
        if hwnd.0.is_null() {
            return;
        }
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_STOP,
            uCount: 0,
            dwTimeout: 0,
        };
        unsafe {
            let _ = FlashWindowEx(&info);
        }
    }

    fn is_above_in_z_order(hwnd: HWND, other: HWND) -> bool {
        if hwnd.0.is_null() || other.0.is_null() || hwnd == other {
            return false;
        }
        // Start at the reference window. Foreground windows usually have very
        // few predecessors, even if there are hundreds of hidden windows below.
        let mut cur = other;
        for _ in 0..512 {
            let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
                break;
            };
            if prev == hwnd {
                return true;
            }
            if prev == cur || prev.0.is_null() {
                break;
            }
            cur = prev;
        }
        false
    }

    fn window_class(hwnd: HWND) -> String {
        let mut class = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        String::from_utf16_lossy(&class[..len.max(0) as usize])
    }

    fn shell_class(class: &str) -> bool {
        matches!(
            class,
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "MultitaskingViewFrame"
                | "XamlExplorerHostIslandWindow"
                | "Progman"
                | "WorkerW"
        )
    }

    fn root_of(hit: HWND) -> HWND {
        unsafe {
            if hit.0.is_null() {
                return hit;
            }
            let root = GetAncestor(hit, GA_ROOT);
            if root.0.is_null() { hit } else { root }
        }
    }

    fn class_windows(class: PCWSTR) -> impl Iterator<Item = HWND> {
        let mut last = HWND::default();
        std::iter::from_fn(move || {
            let next = unsafe { FindWindowExW(None, last, class, None) }.ok()?;
            if next == last {
                return None;
            }
            last = next;
            Some(next)
        })
        .take(64)
    }

    fn click_on_shell() -> bool {
        // A mouse move, typing, or CloudMusic raising itself under a stationary
        // cursor is never evidence of a request to show the player.
        let mut point = POINT::default();
        if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0
            || unsafe { GetCursorPos(&mut point) }.is_err()
        {
            return false;
        }
        let hit = unsafe { WindowFromPoint(point) };
        if shell_class(&window_class(hit)) || shell_class(&window_class(root_of(hit))) {
            return true;
        }
        [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")]
            .into_iter()
            .flat_map(class_windows)
            .any(|bar| {
                let mut r = RECT::default();
                unsafe { GetWindowRect(bar, &mut r) }.is_ok()
                    && (r.left..r.right).contains(&point.x)
                    && (r.top..r.bottom).contains(&point.y)
            })
    }

    fn anchor_style_ok(exstyle: u32, r: RECT, cloaked: u32) -> bool {
        exstyle & WS_EX_TOPMOST.0 == 0 && r.right > r.left && r.bottom > r.top && cloaked == 0
    }

    fn valid_anchor(hwnd: HWND, pids: &[u32]) -> bool {
        unsafe {
            if hwnd.0.is_null()
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || pids.contains(&pid_of(hwnd))
                || shell_class(&window_class(hwnd))
            {
                return false;
            }
            let mut r = RECT::default();
            let mut cloaked = 0u32;
            if GetWindowRect(hwnd, &mut r).is_err() {
                return false;
            }
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                std::ptr::addr_of_mut!(cloaked).cast(),
                size_of::<u32>() as u32,
            );
            anchor_style_ok(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32, r, cloaked)
        }
    }

    fn capture_z_anchor(hwnd: HWND, pids: &[u32]) -> usize {
        let mut cur = hwnd;
        for _ in 0..512 {
            let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
                break;
            };
            if prev == cur || prev.0.is_null() {
                break;
            }
            if valid_anchor(prev, pids) {
                return prev.0 as usize;
            }
            cur = prev;
        }
        0
    }

    fn insert_after(anchor: Option<HWND>, foreground: Option<HWND>, anchor_above_fg: bool) -> HWND {
        if foreground.is_none() {
            return HWND_BOTTOM;
        }
        anchor
            .filter(|_| !anchor_above_fg)
            .or(foreground)
            .unwrap_or(HWND_BOTTOM)
    }

    fn position_below(hwnd: HWND, after: HWND) {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    fn push_back(hwnd: HWND, anchor: HWND, fg: HWND, pids: &[u32]) {
        let after = insert_after(
            valid_anchor(anchor, pids).then_some(anchor),
            valid_anchor(fg, pids).then_some(fg),
            is_above_in_z_order(anchor, fg),
        );
        position_below(hwnd, after);
        if is_above_in_z_order(hwnd, fg) {
            position_below(hwnd, HWND_BOTTOM);
        }
    }

    /// Reliably return focus to the user's previous foreground window across Windows foreground lock.
    unsafe fn restore_foreground(target: HWND, pids: &[u32]) {
        if target.0.is_null()
            || unsafe { !IsWindow(target).as_bool() }
            || pids.contains(&pid_of(target))
        {
            return;
        }
        let current_fg = unsafe { GetForegroundWindow() };
        if current_fg == target {
            return;
        }
        let our_tid = unsafe { GetCurrentThreadId() };
        let fg_tid = if !current_fg.0.is_null() {
            unsafe { GetWindowThreadProcessId(current_fg, None) }
        } else {
            0
        };
        let target_tid = unsafe { GetWindowThreadProcessId(target, None) };
        let attached_fg = fg_tid != 0
            && fg_tid != our_tid
            && unsafe { AttachThreadInput(our_tid, fg_tid, true).as_bool() };
        let attached_target = target_tid != 0
            && target_tid != our_tid
            && target_tid != fg_tid
            && unsafe { AttachThreadInput(our_tid, target_tid, true).as_bool() };
        unsafe {
            if !shell_class(&window_class(target)) {
                let _ = BringWindowToTop(target);
            }
            let _ = SetForegroundWindow(target);
            if GetForegroundWindow() != target && valid_anchor(target, pids) {
                position_below(target, HWND_TOPMOST);
                position_below(target, HWND_NOTOPMOST);
                let _ = SetForegroundWindow(target);
            }
        }
        if attached_target {
            unsafe {
                let _ = AttachThreadInput(our_tid, target_tid, false);
            }
        }
        if attached_fg {
            unsafe {
                let _ = AttachThreadInput(our_tid, fg_tid, false);
            }
        }
    }

    // Ownership changes and restoration share the same lock. An old thread can
    // never restore a new owner's transparency, including on thread-spawn failure.
    fn finish(generation: u64) {
        let mut slot = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|g| g.generation == generation) {
            *slot = None;
        }
    }
    struct Lease(u64);
    impl Drop for Lease {
        fn drop(&mut self) {
            finish(self.0);
        }
    }

    fn recent_click(age: Option<Duration>) -> bool {
        age.is_some_and(|age| age <= Duration::from_millis(1500))
    }

    fn user_takeover(age: Option<Duration>, became_visible: bool, activated: bool) -> bool {
        recent_click(age) && (became_visible || activated)
    }

    impl Guard {
        fn new(located: &Located, generation: u64) -> Self {
            let fg = unsafe { GetForegroundWindow() };
            let main = located.main.as_ref();
            let was_hidden = main.is_none_or(|m| !m.visible);
            let was_iconic = main.is_some_and(|m| unsafe { IsIconic(m.handle()).as_bool() });
            let was_front = located
                .windows
                .iter()
                .any(|w| w.visible && w.handle() == fg && w.class != "OrpheusShadow");
            let policy = Policy::for_window(was_front, was_hidden, was_iconic);
            let lock = if policy.suppresses() {
                ForegroundLock::acquire()
            } else {
                None
            };
            let z_anchor = main
                .filter(|_| policy == Policy::Background)
                .map_or(0, |m| capture_z_anchor(m.handle(), &located.pids));
            Self {
                generation,
                pids: located.pids.clone(),
                main: main.map(|w| w.hwnd),
                layers: Vec::new(),
                policy,
                was_hidden,
                was_iconic,
                fg_before: fg.0 as usize,
                fg_pid: pid_of(fg),
                z_anchor,
                lock,
                user_took_over: false,
                shell_click_at: None,
                pids_checked: Instant::now(),
                started: Instant::now(),
                popup_waves: 0,
                in_wave: false,
            }
        }

        // A tray command can replace the entire CEF host. Keep the original
        // visibility policy even when the primary HWND is gone or has changed.
        fn adopt(&mut self, windows: &[Window]) {
            self.layers.retain(Layer::alive);
            for window in windows {
                if !self
                    .layers
                    .iter()
                    .any(|l| l.hwnd == window.hwnd && l.pid == window.pid)
                {
                    self.layers.push(Layer::new(window));
                }
            }
        }

        fn owns(&self, hwnd: HWND) -> bool {
            self.layers
                .iter()
                .any(|layer| layer.handle() == hwnd && layer.alive())
        }

        fn enforce(&mut self, finishing: bool) -> bool {
            let fg = unsafe { GetForegroundWindow() };
            let activated = self.owns(fg);
            let before = HWND(self.fg_before as *mut _);
            let before = if pid_of(before) == self.fg_pid {
                before
            } else {
                HWND::default()
            };
            let anchor = HWND(self.z_anchor as *mut _);
            let hide = self.policy == Policy::Hidden;
            let mut popup = activated;
            // Never unmask based on coverage. Even a partially exposed player
            // must remain non-activating and transparent through all late waves.
            for layer in &mut self.layers {
                if !layer.alive() {
                    continue;
                }
                let hwnd = layer.handle();
                unsafe {
                    stop_flash(hwnd);
                }
                if !self.policy.suppresses() {
                    continue;
                }
                layer.blind();
                layer.ghost(hide);
                let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
                if hide {
                    if visible || hwnd == fg {
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                        popup = true;
                    }
                } else {
                    let climbed = visible
                        && (is_above_in_z_order(hwnd, anchor) || is_above_in_z_order(hwnd, before));
                    if layer.newly_adopted && Some(layer.hwnd) != self.main {
                        position_below(hwnd, HWND_BOTTOM);
                    } else if finishing || climbed || hwnd == fg {
                        push_back(hwnd, anchor, before, &self.pids);
                    }
                    popup |= climbed;
                }
                layer.newly_adopted = false;
                layer.visible = unsafe { IsWindowVisible(hwnd).as_bool() };
            }
            if !self.policy.suppresses() {
                return false;
            }
            if activated || self.owns(unsafe { GetForegroundWindow() }) {
                unsafe {
                    restore_foreground(before, &self.pids);
                }
                popup = true;
            }
            if popup && !self.in_wave {
                self.popup_waves += 1;
            }
            self.in_wave = popup;
            popup
        }

        fn tick(&mut self) -> Option<bool> {
            if click_on_shell() {
                self.shell_click_at = Some(Instant::now());
            }
            if self.pids_checked.elapsed() >= Duration::from_millis(250) {
                if let Ok(processes) = cloudmusic_processes() {
                    self.pids = processes.into_iter().map(|(pid, _)| pid).collect();
                } else {
                    self.pids
                        .retain(|pid| self.layers.iter().any(|l| l.pid == *pid && l.alive()));
                }
                self.pids_checked = Instant::now();
            }
            self.adopt(&player_windows(&self.pids, false));
            if self.policy.suppresses() {
                let activated = self.owns(unsafe { GetForegroundWindow() });
                let shown = self.layers.iter().any(|layer| {
                    !layer.shadow
                        && !layer.visible
                        && unsafe { IsWindowVisible(layer.handle()).as_bool() }
                });
                if user_takeover(self.shell_click_at.map(|at| at.elapsed()), shown, activated) {
                    self.user_took_over = true;
                    self.lock.take();
                    return None;
                }
            }
            Some(self.enforce(false))
        }
    }

    // One owner for the whole player, including new windows created by a
    // command. Overlapping seeks must not snapshot already-masked styles.
    fn begin_guard(located: &Located) -> ApiResult<u64> {
        let mut slot = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let generation = GUARD_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let inherited = slot.as_ref().is_some_and(|g| {
            g.policy.suppresses() && g.pids.iter().any(|pid| located.pids.contains(pid))
        });
        if !inherited {
            *slot = None;
            *slot = Some(Guard::new(located, generation));
        }
        let g = slot.as_mut().expect("guard owner");
        g.generation = generation;
        g.pids.clone_from(&located.pids);
        g.adopt(&located.windows);
        g.enforce(false);
        guard_log(format_args!(
            "Orpheus guard begin was_hidden={} was_iconic={} was_front={} tracked_windows={} fg_before={:#x} foreground_lock={}",
            g.was_hidden,
            g.was_iconic,
            g.policy == Policy::Foreground,
            g.layers.len(),
            g.fg_before,
            g.lock.is_some()
        ));
        drop(slot);
        if let Err(e) = std::thread::Builder::new()
            .name("orpheus-command-guard".into())
            .spawn(move || {
                let _lease = Lease(generation);
                let _timer = TimerPeriod::begin();
                let start = Instant::now();
                let mut last_popup: Option<Instant> = None;
                loop {
                    {
                        let mut slot = GUARD.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(g) = slot.as_mut().filter(|g| g.generation == generation) else {
                            break;
                        };
                        let Some(popup) = g.tick() else {
                            // Drop under the same lock so a rapid seek cannot inherit a
                            // relinquished guard before its original styles are restored.
                            *slot = None;
                            break;
                        };
                        if popup {
                            last_popup = Some(Instant::now());
                        }
                    }
                    let elapsed_ms = start.elapsed().as_millis() as u64;
                    if guard_expired(
                        elapsed_ms,
                        last_popup.map(|t| t.elapsed().as_millis() as u64),
                    ) {
                        break;
                    }
                    std::thread::sleep(poll_period(elapsed_ms));
                }
            })
        {
            finish(generation);
            return Err(error(e));
        }
        Ok(generation)
    }

    pub fn send_like_shortcut() -> ApiResult<()> {
        // Never release keys held by the user or combine this chord with another modifier.
        if [VK_CONTROL, VK_MENU, VK_L, VK_SHIFT, VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
        {
            return Err(error("请松开快捷键后重试"));
        }
        send_like_keys(|events| unsafe {
            SendInput(events, std::mem::size_of::<INPUT>() as i32) as usize
        })
    }

    fn send_like_keys(mut send: impl FnMut(&[INPUT]) -> usize) -> ApiResult<()> {
        let key = |vk, flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let down = [VK_CONTROL, VK_MENU, VK_L].map(|vk| key(vk, Default::default()));
        let up = [VK_L, VK_MENU, VK_CONTROL].map(|vk| key(vk, KEYEVENTF_KEYUP));
        let pressed = send(&down);
        if pressed == down.len() {
            std::thread::sleep(Duration::from_millis(25));
        }
        // A partial SendInput still requires key-up for the successfully inserted prefix.
        let mut pending = &up[up.len() - pressed..];
        while !pending.is_empty() {
            let released = send(pending);
            if released == 0 {
                return Err(error(
                    "Windows could not release the CloudMusic shortcut keys",
                ));
            }
            pending = &pending[released..];
        }
        if pressed != down.len() {
            return Err(error("Windows could not send Ctrl+Alt+L to CloudMusic"));
        }
        Ok(())
    }

    #[cfg(test)]
    mod guard_tests {
        use super::*;

        #[test]
        fn survives_quiet_gaps_until_late_waves_settle() {
            assert_eq!(poll_period(4199), Duration::from_millis(3));
            assert_eq!(poll_period(4200), Duration::from_millis(30));
            assert!(!guard_expired(8499, None));
            assert!(guard_expired(8500, None));
            assert!(!guard_expired(8199, Some(5000)));
            assert!(guard_expired(8200, Some(1500)));
            // CloudMusic raised the player again at 7900 ms.
            assert!(!guard_expired(9399, Some(1499)));
            assert!(guard_expired(9400, Some(1500)));
            assert!(guard_expired(11500, Some(0)));
        }

        #[test]
        fn takeover_requires_both_a_recent_shell_click_and_activation_or_show() {
            for class in [
                "Shell_TrayWnd",
                "Shell_SecondaryTrayWnd",
                "NotifyIconOverflowWindow",
                "TopLevelWindowForOverflowXamlIsland",
                "MultitaskingViewFrame",
                "XamlExplorerHostIslandWindow",
                "Progman",
                "WorkerW",
            ] {
                assert!(shell_class(class));
            }
            assert!(!shell_class("OrpheusBrowserHost"));
            assert!(!shell_class("OrpheusShadow"));
            assert!(!user_takeover(None, true, true));
            assert!(!user_takeover(Some(Duration::ZERO), false, false));
            assert!(user_takeover(
                Some(Duration::from_millis(1500)),
                false,
                true
            ));
            assert!(user_takeover(Some(Duration::from_millis(450)), true, false));
            assert!(!user_takeover(
                Some(Duration::from_millis(1501)),
                true,
                true
            ));
        }

        #[test]
        fn ghost_keeps_open_taskbar_button_and_detaches_hidden_one() {
            let original = WS_EX_APPWINDOW.0 | WS_EX_CLIENTEDGE.0;
            assert_eq!(
                ghost_style(original, false),
                original | WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0
            );
            let hidden = ghost_style(original, true);
            assert_eq!(
                hidden,
                WS_EX_CLIENTEDGE.0 | WS_EX_LAYERED.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0
            );
            assert_eq!(ghost_style(hidden, true), hidden);
        }

        #[test]
        fn partially_visible_background_is_always_suppressed() {
            let open = Policy::for_window(false, false, false);
            assert_eq!(open, Policy::Background);
            assert!(open.suppresses());
            assert_eq!(Policy::for_window(false, true, false), Policy::Hidden);
            assert_eq!(Policy::for_window(false, false, true), Policy::Hidden);
            assert!(!Policy::for_window(true, false, false).suppresses());
        }

        #[test]
        fn filters_lyrics_and_tiny_helpers_but_adopts_new_hosts_and_large_popups() {
            for initial in [true, false] {
                for class in [
                    "OrpheusDesktopLyric",
                    "OrpheusMiniLyric",
                    "desktopLrcWnd",
                    "NETEASE_LRC",
                ] {
                    assert!(!track_window(class, 1200, 600, true, initial));
                }
                for class in ["OrpheusBrowserHost", "OrpheusShadow", "Chrome_WidgetWin_1"] {
                    assert!(track_window(class, 1, 1, false, initial));
                }
                assert!(!track_window("IME", 1, 1, true, initial));
                assert!(track_window("OtherPopup", 200, 150, true, initial));
            }
            assert!(track_window("OtherPopup", 30, 60, false, true));
            assert!(!track_window("OtherPopup", 199, 150, true, false));
            assert!(!track_window("OtherPopup", 200, 149, true, false));
        }

        #[test]
        fn mask_reapplies_and_restores_on_private_invisible_window() {
            // This unshown test window never receives focus or launches CloudMusic.
            struct Owned(HWND);
            impl Drop for Owned {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            unsafe {
                let owned = Owned(
                    CreateWindowExW(
                        WS_EX_APPWINDOW,
                        w!("STATIC"),
                        None,
                        WS_POPUP,
                        0,
                        0,
                        250,
                        180,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap(),
                );
                let hwnd = owned.0;
                let window = Window {
                    hwnd: hwnd.0 as usize,
                    pid: pid_of(hwnd),
                    class: "STATIC".into(),
                    visible: false,
                    area: 45000,
                };
                let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let mut layer = Layer::new(&window);
                for detach in [false, true] {
                    for _ in 0..2 {
                        layer.blind();
                        layer.ghost(detach);
                        assert_eq!(GetWindowRgnBox(hwnd, &mut RECT::default()), NULLREGION);
                        assert_eq!(
                            GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
                            ghost_style(style, detach)
                        );
                        assert_eq!(attributes(hwnd).unwrap().1, 0);
                        SetWindowRgn(hwnd, HRGN::default(), true);
                        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).unwrap();
                    }
                    layer.blind();
                    layer.ghost(detach);
                    layer.restore();
                    assert_eq!(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32, style);
                    assert_ne!(GetWindowRgnBox(hwnd, &mut RECT::default()), NULLREGION);
                    assert!(!IsWindowVisible(hwnd).as_bool());
                }
                let custom = CreateRectRgn(3, 5, 100, 90);
                assert_ne!(SetWindowRgn(hwnd, custom, true), 0);
                SetWindowLongW(hwnd, GWL_EXSTYLE, (style | WS_EX_LAYERED.0) as i32);
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 137, LWA_ALPHA).unwrap();
                layer.blind();
                layer.ghost(true);
                layer.restore();
                assert_eq!(attributes(hwnd).unwrap().1, 137);
                let mut restored = RECT::default();
                GetWindowRgnBox(hwnd, &mut restored);
                assert_eq!(
                    (restored.left, restored.top, restored.right, restored.bottom),
                    (3, 5, 100, 90)
                );
            }
        }

        #[test]
        fn excludes_topmost_cloaked_and_empty_anchors_and_falls_back_below_foreground() {
            let r = RECT {
                left: -100,
                top: 0,
                right: 10,
                bottom: 50,
            };
            assert!(anchor_style_ok(0, r, 0));
            assert!(!anchor_style_ok(WS_EX_TOPMOST.0 | WS_EX_LAYERED.0, r, 0));
            assert!(!anchor_style_ok(0, r, 2));
            assert!(!anchor_style_ok(0, RECT { right: r.left, ..r }, 0));
            assert!(!anchor_style_ok(0, RECT { bottom: r.top, ..r }, 0));
            // Synthetic handles only. No desktop calls are made by this decision.
            let anchor = HWND(42usize as *mut _);
            let fg = HWND(43usize as *mut _);
            assert_eq!(insert_after(Some(anchor), Some(fg), false), anchor);
            assert_eq!(insert_after(Some(anchor), Some(fg), true), fg);
            assert_eq!(insert_after(None, Some(fg), false), fg);
            assert_eq!(insert_after(None, None, false), HWND_BOTTOM);
            assert_eq!(insert_after(Some(anchor), None, true), HWND_BOTTOM);
            assert_eq!(insert_after(Some(anchor), None, false), HWND_BOTTOM);
        }
    }

    #[cfg(test)]
    mod shortcut_tests {
        use super::*;

        #[test]
        fn shortcut_releases_only_the_pressed_keys_in_reverse() {
            for count in 0..=3 {
                let mut calls = 0;
                let result = send_like_keys(|inputs| {
                    let keyboard = inputs
                        .iter()
                        .map(|i| unsafe { i.Anonymous.ki })
                        .collect::<Vec<_>>();
                    let keys = keyboard.iter().map(|k| k.wVk).collect::<Vec<_>>();
                    let chord = [VK_CONTROL, VK_MENU, VK_L];
                    calls += 1;
                    if calls == 1 {
                        assert_eq!(keys, chord);
                        assert!(keyboard.iter().all(|k| k.dwFlags.0 == 0));
                        return count;
                    }
                    assert_eq!(
                        keys,
                        chord[..count].iter().rev().copied().collect::<Vec<_>>()
                    );
                    assert!(keyboard.iter().all(|k| k.dwFlags == KEYEVENTF_KEYUP));
                    inputs.len()
                });
                assert_eq!(result.is_ok(), count == 3);
                assert_eq!(calls, if count == 0 { 1 } else { 2 });
            }
        }
    }

    pub fn transport(action: super::MusicAction, state: super::PlaybackState) -> ApiResult<()> {
        let json = super::transport_json(action, state)
            .ok_or_else(|| error("Unsupported transport action"))?;
        send_command(json)
    }

    pub fn seek(position_ms: u64) -> ApiResult<()> {
        send_command(&seek_json(position_ms))
    }

    pub fn set_play_mode(mode: MusicPlayMode) -> ApiResult<()> {
        send_command(&mode_json(mode))
    }

    pub fn play_track(song_id: u64, restart: bool) -> ApiResult<()> {
        for (delay, json) in track_commands(song_id, restart) {
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            send_command(&json)?;
        }
        Ok(())
    }

    fn send_command(json: &str) -> ApiResult<()> {
        let located = locate()?;
        let generation = begin_guard(&located)?;
        let uri = command_uri(json);
        let result = if let Some(exe) = located.exe {
            std::process::Command::new(exe)
                .env_remove("LUODESK_NETEASE_COOKIE")
                .arg(format!("--webcmd={uri}"))
                .creation_flags(0x0800_0000)
                .spawn()
                .map(|child| {
                    // Include the command's own process immediately, before
                    // the next periodic CloudMusic process-list refresh.
                    let mut slot = GUARD.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(g) = slot.as_mut().filter(|g| g.generation == generation)
                        && !g.pids.contains(&child.id())
                    {
                        g.pids.push(child.id());
                    }
                })
                .map_err(error)
        } else {
            let uri: Vec<u16> = uri.encode_utf16().chain(Some(0)).collect();
            let result = unsafe {
                ShellExecuteW(None, w!("open"), PCWSTR(uri.as_ptr()), None, None, SW_HIDE)
            };
            if result.0 as isize <= 32 {
                Err(error(format!(
                    "Orpheus ShellExecuteW failed: {}",
                    result.0 as isize
                )))
            } else {
                Ok(())
            }
        };
        if result.is_err() {
            finish(generation);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn build_seek_uri(ms: u64) -> String {
        command_uri(&seek_json(ms))
    }
    fn build_play_mode_uri(mode: MusicPlayMode) -> String {
        command_uri(&mode_json(mode))
    }
    fn build_play_track_uri(id: u64) -> String {
        command_uri(&track_json(id))
    }
    fn unbase64(s: &str) -> Vec<u8> {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut acc = 0u32;
        let mut bits = 0;
        let mut result = Vec::new();
        for b in s.bytes().take_while(|&b| b != b'=') {
            acc = (acc << 6) | alphabet.iter().position(|&x| x == b).unwrap() as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                result.push((acc >> bits) as u8);
            }
        }
        result
    }
    #[test]
    fn transport_targets_cloudmusic_with_explicit_playback_intent() {
        use PlaybackState::{Paused, Playing, Stopped};
        for (action, state, expected) in [
            (MusicAction::Play, Paused, "resume"),
            (MusicAction::Pause, Playing, "pause"),
            (MusicAction::Toggle, Playing, "pause"),
            (MusicAction::Toggle, Paused, "resume"),
            (MusicAction::Toggle, Stopped, "resume"),
            (MusicAction::Next, Playing, "next"),
            (MusicAction::Previous, Paused, "previous"),
        ] {
            let uri = command_uri(transport_json(action, state).unwrap());
            let json = unbase64(uri.strip_prefix("orpheus://").unwrap());
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&json).unwrap(),
                serde_json::json!({"cmd":expected})
            );
        }
        assert!(transport_json(MusicAction::Seek, Playing).is_none());
    }

    #[test]
    fn only_reselecting_current_track_seeks_and_resumes() {
        let ordinary = track_commands(42, false);
        assert_eq!(ordinary, [(0, track_json(42))]);
        let restart = track_commands(42, true);
        assert_eq!(restart.len(), 3);
        assert_eq!(restart[0], ordinary[0]);
        assert_eq!(restart[1].1, r#"{"cmd":"seek","value":0}"#);
        assert_eq!(restart[2].1, r#"{"cmd":"resume"}"#);
    }
    #[test]
    fn mode_and_track_uris_match_webcmd() {
        let decode = |uri: String| {
            String::from_utf8(unbase64(uri.strip_prefix("orpheus://").unwrap())).unwrap()
        };
        for (mode, value) in [
            (MusicPlayMode::Order, "order"),
            (MusicPlayMode::ListLoop, "cycle"),
            (MusicPlayMode::SingleLoop, "single"),
            (MusicPlayMode::Shuffle, "random"),
        ] {
            assert_eq!(
                decode(build_play_mode_uri(mode)),
                format!(r#"{{"cmd":"mode","value":"{value}"}}"#)
            );
        }
        assert_eq!(
            decode(build_play_track_uri(550137051)),
            r#"{"cmd":"play","type":"song","id":"550137051"}"#
        );
    }
    #[test]
    fn seek_uri_contains_exact_json_and_standard_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        for ms in [0, 1, 999, 1000, 42500, 123456789] {
            let uri = build_seek_uri(ms);
            let bytes = unbase64(uri.strip_prefix("orpheus://").unwrap());
            assert_eq!(
                String::from_utf8(bytes.clone()).unwrap(),
                format!(
                    "{{\"cmd\":\"seek\",\"value\":{}.{:03}}}",
                    ms / 1000,
                    ms % 1000
                )
            );
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["cmd"], "seek");
            assert_eq!(json["value"].as_f64().unwrap(), ms as f64 / 1000.0);
        }
    }
}
