//! Win32 window + tray icon. Closing the window hides it; the tray menu exits.
use std::{
    cell::RefCell,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetSystemDirectoryW, Threading::CreateMutexW},
        UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HSTRING, PCWSTR, w},
};

use crate::{Act, Mode, R, View, Worker, journal, on_ac, spawn_worker};

// COLORREF is 0x00BBGGRR
pub const GREY: u32 = 0xB8B0A8;
pub const CYAN: u32 = 0xDCD334;
pub const GREEN: u32 = 0x7CCB5C;
pub const YELLOW: u32 = 0x4CC4F0;
pub const RED: u32 = 0x405CFF;
const DIM: u32 = 0x80766E;
const WHITE: u32 = 0xF8F4F0;
const BG: u32 = 0x261C18;
const BTN: u32 = 0x40322C;

const W: i32 = 320;
const H: i32 = 166;
const CLASS: PCWSTR = w!("OmenPanelWindow");
const WM_TRAY: u32 = WM_APP + 1;
/// The worker published new data; wparam = 1 when the overheat guard kicked in.
const WM_VIEW: u32 = WM_APP + 2;
/// Silence from the worker after which the window says so.
const STUCK: Duration = Duration::from_secs(5);
const MENU_SHOW: usize = 1;
const MENU_AUTORUN: usize = 2;
const MENU_EXIT: usize = 3;

struct Ui {
    worker: Worker,
    v: View,
    tip: String,
    last_view: Instant,
    ac: bool,
    font: HFONT,
    icon: HICON,
    dpi: i32,
    taskbar_created: u32,
}

// Never hold this borrow across a call that can dispatch messages back to wndproc
// (ShowWindow, menus, message boxes); the try_borrow below drops such re-entry.
thread_local!(static UI: RefCell<Option<Ui>> = const { RefCell::new(None) });

fn with<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

// ------------------------------------------------------------------- autostart
/// Admin-only folder: a task that runs elevated must not point at a file any program
/// of the user can replace.
fn install_dir() -> Option<PathBuf> {
    let mut b = [0u16; MAX_PATH as usize];
    // not %ProgramFiles%: the user's own environment can override that
    unsafe { SHGetFolderPathW(None, CSIDL_PROGRAM_FILES as i32, None, 0, &mut b) }.ok()?;
    Some(PathBuf::from(wide(&b)).join("OmenPanel"))
}

/// Config, journal and recordings: the installed copy's folder, else next to the exe.
pub fn data_dir() -> PathBuf {
    let own = || std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_path_buf()));
    install_dir().filter(|d| d.is_dir()).or_else(own).unwrap_or_default()
}

/// Copy this exe (and the config, once) to the install folder.
fn install() -> R<PathBuf> {
    let src = std::env::current_exe()?;
    let dir = install_dir().ok_or("нет Program Files")?;
    let dst = dir.join("omen.exe");
    if src != dst {
        std::fs::create_dir_all(&dir)?;
        if dst.exists() {
            std::fs::rename(&dst, dir.join("omen.old.exe"))?; // works even while it runs
        }
        std::fs::copy(&src, &dst)?;
        let (from, to) = (src.with_file_name("omen.cfg"), dir.join("omen.cfg"));
        if from.exists() && !to.exists() {
            std::fs::copy(from, to)?;
        }
    }
    Ok(dst)
}

fn wide(b: &[u16]) -> String {
    String::from_utf16_lossy(b.split(|&c| c == 0).next().unwrap_or_default())
}

/// Run a tool from System32 by full path: by name, Windows looks next to our exe first.
fn quiet(exe: &str, args: &[&str]) -> bool {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut b = [0u16; MAX_PATH as usize];
    unsafe { GetSystemDirectoryW(Some(&mut b)) };
    let sys = PathBuf::from(wide(&b));
    Command::new(sys.join(exe))
        .args(args)
        .env("PSModulePath", sys.join("WindowsPowerShell\\v1.0\\Modules"))
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success())
}

fn powershell(script: &str) -> bool {
    quiet("WindowsPowerShell\\v1.0\\powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script])
}

fn autorun_on() -> bool {
    quiet("schtasks.exe", &["/Query", "/TN", "OmenPanel"]) // much faster than PowerShell
}

/// A scheduled task, not the Run key: that one cannot start an elevated exe.
/// The task defaults (no start on battery, killed after 72 h) are wrong for this.
pub fn set_autorun(on: bool) -> bool {
    if !on {
        return powershell("$ErrorActionPreference='Stop'; Unregister-ScheduledTask OmenPanel -Confirm:$false");
    }
    let exe = match install() {
        Ok(p) => p,
        Err(e) => {
            journal(&format!("Не скопировать в Program Files: {e}"));
            return false;
        }
    };
    let exe = exe.display().to_string().replace('\'', "''");
    powershell(&format!(
        "$ErrorActionPreference='Stop'; $u=[Security.Principal.WindowsIdentity]::GetCurrent().Name; \
         Register-ScheduledTask OmenPanel -Force \
         -Action (New-ScheduledTaskAction -Execute ('\"' + '{exe}' + '\"') -Argument '--tray') \
         -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $u) \
         -Principal (New-ScheduledTaskPrincipal -UserId $u -LogonType Interactive -RunLevel Highest) \
         -Settings (New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries \
         -ExecutionTimeLimit ([TimeSpan]::Zero))"
    ))
}

// ------------------------------------------------------------------------ tray
fn tray(hwnd: HWND, op: NOTIFY_ICON_MESSAGE) {
    let Some((icon, tip)) = with(|u| (u.icon, u.v.tip())) else { return };
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (dst, c) in d.szTip[..127].iter_mut().zip(tip.encode_utf16()) {
        *dst = c;
    }
    unsafe {
        // modify fails when the icon is missing (explorer was not up yet): add it
        if !Shell_NotifyIconW(op, &d).as_bool() && op == NIM_MODIFY {
            let _ = Shell_NotifyIconW(NIM_ADD, &d);
        }
    }
}

fn show(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
    on_timer(hwnd); // tells the worker that somebody is looking
}

fn menu(hwnd: HWND) {
    let auto = autorun_on();
    let cmd = unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, MENU_SHOW, w!("Открыть"));
        let _ = AppendMenuW(m, if auto { MF_CHECKED } else { MF_STRING }, MENU_AUTORUN, w!("Запускать с Windows"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, MENU_EXIT, w!("Выход (кулеры вернутся BIOS)"));
        let _ = SetMenuDefaultItem(m, MENU_SHOW as u32, 0);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd); // otherwise the menu does not close on click-away
        let r = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(m);
        r.0 as usize
    };
    match cmd {
        MENU_SHOW => show(hwnd),
        MENU_AUTORUN => {
            if !set_autorun(!auto) {
                unsafe { MessageBoxW(Some(hwnd), w!("Не удалось изменить автозапуск."), w!("OMEN"), MB_ICONWARNING) };
            }
        }
        MENU_EXIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        _ => {}
    }
}

fn is_open(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

fn start_worker(hwnd: HWND) -> Worker {
    let h = hwnd.0 as isize; // HWND is not Send, PostMessage is thread-safe
    spawn_worker(move |hot| unsafe {
        let _ = PostMessageW(Some(HWND(h as _)), WM_VIEW, WPARAM(hot as usize), LPARAM(0));
    })
}

fn on_timer(hwnd: HWND) {
    let visible = is_open(hwnd);
    with(|u| u.worker.visible.store(visible, Relaxed));
    if visible {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false); // "stuck" and old messages
        }
    }
}

fn on_view(hwnd: HWND, hot: bool) {
    let new_tip = with(|u| {
        u.v = u.worker.view.lock().unwrap().clone();
        u.last_view = Instant::now();
        let tip = u.v.tip();
        let new = tip != u.tip;
        u.tip = tip;
        new
    });
    if new_tip == Some(true) {
        tray(hwnd, NIM_MODIFY);
    }
    unsafe {
        if hot {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

// --------------------------------------------------------------------- drawing
fn heat(t: Option<i32>, warn: i32) -> u32 {
    match t {
        None => DIM,
        Some(t) if t >= warn => RED,
        Some(t) if t >= warn - 15 => YELLOW,
        _ => GREEN,
    }
}

impl Ui {
    fn rect(&self, [x, y, w, h]: [i32; 4]) -> RECT {
        let s = |v: i32| v * self.dpi / 96;
        RECT { left: s(x), top: s(y), right: s(x + w), bottom: s(y + h) }
    }

    fn paint(&self, dc: HDC) {
        let fill = |r: [i32; 4], c: u32| unsafe {
            let b = CreateSolidBrush(COLORREF(c));
            FillRect(dc, &self.rect(r), b);
            let _ = DeleteObject(b.into());
        };
        let text = |r: [i32; 4], s: &str, c: u32, align: DRAW_TEXT_FORMAT| unsafe {
            if s.is_empty() {
                return; // an empty Vec has a dangling pointer and DrawTextW reads it
            }
            SetTextColor(dc, COLORREF(c));
            let mut s: Vec<u16> = s.encode_utf16().collect();
            DrawTextW(dc, &mut s, &mut self.rect(r), align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
        };
        unsafe {
            SelectObject(dc, self.font.into());
            SetBkMode(dc, TRANSPARENT);
        }
        fill([0, 0, W + 1, H + 1], BG);

        let a = &self.v;
        let nd = || "н/д".to_string();
        let gt = a.gpu.as_ref().map(|g| g.t as i32);
        let deg = |t: Option<i32>| t.map_or(nd(), |t| format!("{t}°"));
        let fan = a.lv.map_or(0.0, |l| l.0 as f32 / a.cfg.ceil1 as f32);
        let rows = [
            (
                "Плата",
                deg(a.t),
                a.t.unwrap_or(0) as f32 / 100.0,
                heat(a.t, a.cfg.guard_cpu as i32),
                format!("CPU {}%  ОЗУ {:.1}/{:.0}", a.load.map_or(nd(), |l| format!("{l:.0}")), a.ram.0, a.ram.1),
            ),
            (
                "GPU",
                deg(gt),
                gt.unwrap_or(0) as f32 / 100.0,
                heat(gt, a.cfg.guard_gpu as i32),
                a.gpu.as_ref().map_or(nd(), |g| {
                    let n = |v: Option<u32>| v.map_or(nd(), |v| v.to_string());
                    format!("{}%  {} Вт  {} МГц", n(g.util), n(g.w.map(|w| w.round() as u32)), n(g.mhz))
                }),
            ),
            (
                "Кулеры",
                String::new(),
                fan,
                CYAN,
                a.lv.map_or(nd(), |l| format!("{} / {} об/мин", l.0 as u32 * 100, l.1 as u32 * 100)),
            ),
        ];
        for (i, (name, val, frac, col, info)) in rows.iter().enumerate() {
            let y = 8 + i as i32 * 24;
            text([12, y, 50, 22], name, DIM, DT_LEFT);
            text([51, y, 32, 22], val, *col, DT_LEFT);
            fill([84, y + 8, 78, 6], BTN);
            fill([84, y + 8, (78.0 * frac.clamp(0.0, 1.0)) as i32, 6], *col);
            text([168, y, 140, 22], info, WHITE, DT_RIGHT);
        }
        for (r, label, _, on) in a.buttons() {
            fill(r, if on { CYAN } else { BTN });
            text(r, &label, if on { BG } else { WHITE }, DT_CENTER);
        }
        let status = [12, 141, W - 24, 20];
        if self.last_view.elapsed() > STUCK {
            text(status, "BIOS не отвечает, жду…", RED, DT_LEFT);
        } else if !a.connected {
            text(status, "Нет связи с BIOS, переподключаюсь…", RED, DT_LEFT);
        } else if Instant::now() < a.msg.2 {
            text(status, &a.msg.0, a.msg.1, DT_LEFT);
        } else if a.latched {
            text(status, "Был перегрев: максимум до перезагрузки", RED, DT_LEFT);
        } else if a.forced {
            text(status, "Защита: максимум, пока не остынет", RED, DT_LEFT);
        }
    }
}

fn on_paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        let mem = CreateCompatibleDC(Some(dc));
        let bmp = CreateCompatibleBitmap(dc, r.right, r.bottom);
        let old = SelectObject(mem, bmp.into());
        if with(|u| u.paint(mem)).is_some() {
            let _ = BitBlt(dc, 0, 0, r.right, r.bottom, Some(mem), 0, 0, SRCCOPY);
        }
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Same keys as before, in both keyboard layouts.
fn key(c: char) -> Option<Act> {
    Some(match c.to_lowercase().next()? {
        c @ '1'..='5' => Act::Pct((c as u32 - '0' as u32) * 20),
        '+' | '=' => Act::Nudge(1),
        '-' => Act::Nudge(-1),
        'a' | 'ф' => Act::Auto,
        'c' | 'с' => Act::Curve,
        'p' | 'з' => Act::Perf,
        'g' | 'п' => Act::Tgp,
        'l' | 'д' => Act::Log,
        _ => return None,
    })
}

fn act(hwnd: HWND, a: Act) {
    with(|u| {
        let _ = u.worker.tx.send(a);
        // instant feedback; the worker's next view brings the real state
        match a {
            Act::Auto => (u.v.forced, u.v.cfg.mode) = (false, Mode::Auto),
            Act::Curve => (u.v.forced, u.v.cfg.mode) = (false, Mode::Curve),
            Act::Pct(p) => {
                let (f1, f2) = u.v.preset(p);
                (u.v.forced, u.v.cfg.mode, u.v.cfg.f1, u.v.cfg.f2) = (false, Mode::Manual, f1, f2);
            }
            _ => {}
        }
    });
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => on_timer(hwnd),
        WM_VIEW => on_view(hwnd, wp.0 == 1),
        WM_PAINT => on_paint(hwnd),
        WM_ERASEBKGND => return LRESULT(1),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let p = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
            let hit = with(|u| {
                u.v.buttons().into_iter().find(|b| unsafe { PtInRect(&u.rect(b.0), p).as_bool() }).map(|b| b.2)
            });
            if let Some(Some(a)) = hit {
                act(hwnd, a);
            }
        }
        WM_CHAR => match char::from_u32(wp.0 as u32) {
            Some('\x1b') => unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            },
            Some(c) => {
                if let Some(a) = key(c) {
                    act(hwnd, a);
                }
            }
            None => {}
        },
        WM_CLOSE => unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        },
        WM_TRAY => match lp.0 as u32 {
            WM_LBUTTONUP => {
                if is_open(hwnd) {
                    unsafe { let _ = ShowWindow(hwnd, SW_HIDE); }
                } else {
                    show(hwnd);
                }
            }
            WM_RBUTTONUP => menu(hwnd),
            _ => {}
        },
        WM_POWERBROADCAST if [PBT_APMRESUMEAUTOMATIC, PBT_APMPOWERSTATUSCHANGE].contains(&(wp.0 as u32)) => {
            // the status event also fires on every battery percent
            let (ac, woke) = (on_ac(), wp.0 as u32 == PBT_APMRESUMEAUTOMATIC);
            with(|u| {
                if woke || ac != u.ac {
                    let _ = u.worker.tx.send(Act::Restore);
                }
                u.ac = ac;
            });
            return LRESULT(1);
        }
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE);
            if let Some(u) = UI.take() {
                // the worker ends after releasing the fans; do not wait for a hung one
                let _ = u.worker.tx.send(Act::Quit);
                let t0 = Instant::now();
                while !u.worker.thread.is_finished() && t0.elapsed() < Duration::from_secs(4) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            unsafe { PostQuitMessage(0) };
        }
        _ => {
            // explorer (re)started and lost our icon
            if msg >= 0xC000 && with(|u| u.taskbar_created) == Some(msg) {
                tray(hwnd, NIM_ADD);
            }
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
    }
    LRESULT(0)
}

pub fn run(hidden: bool) -> R<()> {
    unsafe {
        let _mutex = CreateMutexW(None, false, w!("OmenPanelSingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(CLASS, None)
                && !hidden
            {
                let _ = ShowWindow(h, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(h);
            }
            return Ok(());
        }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        let dpi = GetDpiForSystem() as i32;
        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        let icon = |m| {
            let n = GetSystemMetrics(m);
            LoadImageW(Some(inst), PCWSTR(1 as _), IMAGE_ICON, n, n, LR_DEFAULTCOLOR).map(|h| HICON(h.0))
        };
        let small = icon(SM_CXSMICON)?;
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            style: CS_DBLCLKS,
            hInstance: inst,
            hIcon: icon(SM_CXICON)?,
            hIconSm: small,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        });
        let font = CreateFontW(
            -12 * dpi / 96, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, 0, w!("Segoe UI"),
        );
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut r = RECT { left: 0, top: 0, right: W * dpi / 96, bottom: H * dpi / 96 };
        AdjustWindowRectEx(&mut r, style, false, WINDOW_EX_STYLE(0))?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        // next to the tray
        let mut area = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut _ as _), Default::default())?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), CLASS, w!("OMEN"), style,
            area.right - w - 8, area.bottom - h - 8, w, h, None, None, Some(inst), None,
        )?;
        let worker = start_worker(hwnd);
        let v = worker.view.lock().unwrap().clone();
        let ui = Ui { worker, v, tip: String::new(), last_view: Instant::now(), ac: on_ac(), font, icon: small, dpi, taskbar_created };
        UI.set(Some(ui));
        journal("Запуск");
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        // we run elevated, explorer does not: let its broadcast through
        let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, None);
        tray(hwnd, NIM_ADD);
        if !hidden {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        on_timer(hwnd);
        SetTimer(Some(hwnd), 1, 1000, None);

        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    Ok(())
}

pub fn fatal(e: &str) {
    unsafe { MessageBoxW(None, &HSTRING::from(e), w!("OMEN"), MB_ICONERROR) };
}
