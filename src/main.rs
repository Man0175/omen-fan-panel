//! omen - fan / power / telemetry panel for HP OMEN 15-dh (Rust port of omen-tui.ps1).
//!
//! HP BIOS WMI: root\wmi:hpqBIntM.hpqBIOSInt128, Command 0x20008
//!   0x1A write perf mode {0xFF, mode, 0, 0}     0x23 read CPU temp (C)
//!   0x21 read GPU cfg (needs 4-byte input)      0x27 write FanMax flag
//!   0x22 write GPU cfg {tgp, ppab, dstate, 0}   0x2D read / 0x2E write fan levels (RPM/100)
//! hpqBData must be exactly Size bytes; reads with no payload use Size=0 + 128-byte buffer.
//!
//! Measured on this machine:
//!   * no tachometer - fan numbers are the commanded setpoint, not a measurement
//!   * BIOS reclaims the fans in < 5 s -> keepalive re-asserts the setpoint
//!   * usable levels 21..60; 0 = BIOS curve; 1..20 stall the fans
//!   * FanMax is a one-way latch (only a reboot clears it) -> used for overheat only

#![windows_subsystem = "windows"]

mod ui;

use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use nvml_wrapper::{
    Nvml,
    enum_wrappers::device::{Clock, TemperatureSensor},
};
use windows::Win32::{
    Foundation::FILETIME,
    System::{
        SystemInformation::{GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use wmi::{IWbemClassWrapper, Variant, WMIConnection};

use ui::{CYAN, GREEN, GREY, RED, YELLOW};

type R<T> = Result<T, Box<dyn std::error::Error>>;

const HW_MIN: u8 = 21;
const HW_MAX: u8 = 60;
const GUARD_C: i32 = 90;
const WARN_CPU: i32 = 90;
const WARN_GPU: i32 = 85;
const KEEPALIVE: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_secs(1);
/// Repeat perf mode + TGP + levels: the BIOS drops them silently (charger, sleep).
const REFRESH: Duration = Duration::from_secs(60);
const MODES: [(&str, u8); 3] = [("Default", 0x30), ("Performance", 0x31), ("Cool", 0x50)];

// ------------------------------------------------------------------ BIOS layer
struct Bios {
    con: WMIConnection,
    path: String,
    data_cls: IWbemClassWrapper,
    params_cls: IWbemClassWrapper,
}

impl Bios {
    fn open() -> R<Self> {
        let con = WMIConnection::with_namespace_path("root\\wmi")?;
        let inst = con.exec_query("SELECT * FROM hpqBIntM")?.next().ok_or("hpqBIntM не найден")??;
        let path = inst.path()?;
        let data_cls = con.get_object("hpqBDataIn")?;
        let params_cls = con.get_object("hpqBIntM")?.get_method("hpqBIOSInt128")?.ok_or("нет hpqBIOSInt128")?;
        Ok(Self { con, path, data_cls, params_cls })
    }

    fn call(&self, cmd: u32, payload: &[u8]) -> R<(u32, Vec<u8>)> {
        let d = self.data_cls.spawn_instance()?;
        d.put_property("Sign", vec![0x53u8, 0x45, 0x43, 0x55])?;
        d.put_property("Command", Variant::I4(0x20008))?;
        d.put_property("CommandType", Variant::I4(cmd as i32))?;
        d.put_property("Size", Variant::I4(payload.len() as i32))?;
        let buf = if payload.is_empty() { vec![0u8; 128] } else { payload.to_vec() };
        d.put_property("hpqBData", buf)?;
        let p = self.params_cls.spawn_instance()?;
        p.put_property("InData", d)?;
        let out = self.con.exec_method(&self.path, "hpqBIOSInt128", Some(&p))?.ok_or("нет OutData")?;
        let Variant::Object(o) = out.get_property("OutData")? else { return Err("OutData не объект".into()) };
        let rc = match o.get_property("rwReturnCode")? {
            Variant::UI4(v) => v,
            Variant::I4(v) => v as u32,
            _ => u32::MAX,
        };
        let data: Vec<u8> = o.get_property("Data")?.try_into().unwrap_or_default();
        Ok((rc, data))
    }
}

// ---------------------------------------------------------------- config store
/// Last user choices, restored on start. None = never touched, leave BIOS as is.
#[derive(Clone)]
struct Cfg {
    manual: bool,
    f1: u8,
    f2: u8,
    perf: Option<usize>,
    tgp: Option<bool>,
    ceil1: u8,
    ceil2: u8,
}

impl Cfg {
    fn load(path: &PathBuf) -> Self {
        let mut c = Cfg { manual: false, f1: HW_MIN, f2: HW_MIN, perf: None, tgp: None, ceil1: 57, ceil2: 59 };
        for line in fs::read_to_string(path).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let n = v.parse::<u8>().ok();
            match k {
                "mode" => c.manual = v == "manual",
                "fan1" => c.f1 = n.unwrap_or(c.f1),
                "fan2" => c.f2 = n.unwrap_or(c.f2),
                "perf" => c.perf = MODES.iter().position(|m| m.0 == v),
                "tgp" => c.tgp = n.map(|x| x == 1),
                "ceil1" => c.ceil1 = n.unwrap_or(c.ceil1),
                "ceil2" => c.ceil2 = n.unwrap_or(c.ceil2),
                _ => {}
            }
        }
        // never trust a hand-edited file to command a stalling or out-of-range level
        let clamp = |x: u8| x.clamp(HW_MIN, HW_MAX);
        (c.f1, c.f2, c.ceil1, c.ceil2) = (clamp(c.f1), clamp(c.f2), clamp(c.ceil1), clamp(c.ceil2));
        c
    }

    fn save(&self, path: &PathBuf) {
        let mut s = format!(
            "mode={}\nfan1={}\nfan2={}\nceil1={}\nceil2={}\n",
            if self.manual { "manual" } else { "auto" },
            self.f1, self.f2, self.ceil1, self.ceil2
        );
        if let Some(p) = self.perf {
            s += &format!("perf={}\n", MODES[p].0);
        }
        if let Some(t) = self.tgp {
            s += &format!("tgp={}\n", t as u8);
        }
        let _ = fs::write(path, s);
    }
}

// ------------------------------------------------------------------- telemetry
#[derive(Clone)]
struct Gpu {
    t: u32,
    w: f32,
    mhz: u32,
    util: u32,
}

fn read_gpu(nvml: &Option<Nvml>) -> Option<Gpu> {
    let d = nvml.as_ref()?.device_by_index(0).ok()?;
    Some(Gpu {
        t: d.temperature(TemperatureSensor::Gpu).ok()?,
        w: d.power_usage().ok()? as f32 / 1000.0,
        mhz: d.clock_info(Clock::SM).ok()?,
        util: d.utilization_rates().ok()?.gpu,
    })
}

/// (idle, total) in 100 ns ticks; kernel time already includes idle.
fn cpu_times() -> (u64, u64) {
    let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    let _ = unsafe { GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)) };
    let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    (f(i), f(k) + f(u))
}

/// (used GB, total GB)
fn ram() -> (f32, f32) {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let _ = unsafe { GlobalMemoryStatusEx(&mut m) };
    let gb = |b: u64| b as f32 / (1u64 << 30) as f32;
    (gb(m.ullTotalPhys - m.ullAvailPhys), gb(m.ullTotalPhys))
}

fn now(fmt_file: bool) -> String {
    let t = unsafe { GetLocalTime() };
    if fmt_file {
        format!("{:04}{:02}{:02}-{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
    } else {
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }
}

// ------------------------------------------------------------------------- app
/// Everything the window needs. The worker publishes a copy after every step.
#[derive(Clone)]
struct View {
    cfg: Cfg,
    connected: bool,
    t: Option<i32>,
    lv: Option<(u8, u8)>,
    gpu: Option<Gpu>,
    load: Option<f32>,
    ram: (f32, f32),
    tgp: Option<bool>,
    /// Overheat guard holds the fans at the ceiling. Never written to the config.
    forced: bool,
    /// FanMax was latched on; only a reboot clears it.
    overheated: bool,
    logging: bool,
    msg: (String, u32, Instant),
    /// Actions this worker has carried out.
    done: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Auto,
    Pct(u32),
    Nudge(i8),
    Perf,
    Tgp,
    Log,
    /// Wake from sleep / charger plugged or unplugged: the BIOS may have reset everything.
    Restore,
    /// Exit: hand the fans back.
    Quit,
}

fn pct_to_level(pct: u32, ceil: u8) -> u8 {
    // map onto the usable range: from 0 it would ask for stalling levels
    let l = HW_MIN as f32 + (ceil - HW_MIN) as f32 * pct as f32 / 100.0;
    (l.round() as u8).clamp(HW_MIN, HW_MAX)
}

impl View {
    fn new(cfg_path: &PathBuf) -> Self {
        View {
            cfg: Cfg::load(cfg_path),
            connected: true,
            t: None,
            lv: None,
            gpu: None,
            load: None,
            ram: ram(),
            tgp: None,
            forced: false,
            overheated: false,
            logging: false,
            msg: (String::new(), GREY, Instant::now()),
            done: 0,
        }
    }

    /// Levels we are holding, or None when the BIOS curve is in charge.
    fn target(&self) -> Option<(u8, u8)> {
        if self.forced {
            Some((self.cfg.ceil1, self.cfg.ceil2))
        } else {
            self.cfg.manual.then_some((self.cfg.f1, self.cfg.f2))
        }
    }

    fn preset(&self, p: u32) -> (u8, u8) {
        (pct_to_level(p, self.cfg.ceil1), pct_to_level(p, self.cfg.ceil2))
    }

    fn say(&mut self, s: impl Into<String>, c: u32) {
        self.msg = (s.into(), c, Instant::now() + Duration::from_secs(5));
    }

    fn tip(&self) -> String {
        let t = self.t.map_or("н/д".into(), |t| format!("{t}°C"));
        let f = self.lv.map_or("н/д".into(), |l| format!("{}/{}", l.0 as u32 * 100, l.1 as u32 * 100));
        let m = if self.target().is_some() { "ручной" } else { "авто" };
        format!("OMEN  CPU {t}\nКулеры {f} ({m})")
    }

    /// (rect x,y,w,h in logical px, label, action, highlighted)
    fn buttons(&self) -> Vec<([i32; 4], String, Act, bool)> {
        let mut v = vec![([12, 84, 46, 24], "Авто".into(), Act::Auto, self.target().is_none())];
        for i in 0..5 {
            let p = (i as u32 + 1) * 20;
            let on = self.target() == Some(self.preset(p));
            v.push(([62 + i * 39, 84, 36, 24], format!("{p}%"), Act::Pct(p), on));
        }
        v.push(([257, 84, 24, 24], "−".into(), Act::Nudge(-1), false));
        v.push(([284, 84, 24, 24], "+".into(), Act::Nudge(1), false));
        let perf = self.cfg.perf.map_or("режим ?", |p| MODES[p].0);
        v.push(([12, 113, 110, 24], perf.into(), Act::Perf, false));
        let tgp = match self.tgp {
            Some(true) => "TGP: выс.",
            Some(false) => "TGP: базов.",
            None => "TGP: н/д",
        };
        v.push(([126, 113, 94, 24], tgp.into(), Act::Tgp, self.tgp == Some(true)));
        v.push(([224, 113, 84, 24], "Запись".into(), Act::Log, self.logging));
        v
    }
}

/// Event journal next to the exe, for "it stopped working" questions.
fn journal(s: &str) {
    let Ok(p) = std::env::current_exe().map(|e| e.with_file_name("omen.log")) else { return };
    let big = fs::metadata(&p).is_ok_and(|m| m.len() > 256 * 1024);
    let f = fs::OpenOptions::new().create(true).write(true).append(!big).truncate(big).open(p);
    if let Ok(mut f) = f {
        let _ = f.write_all(format!("{} {s}\n", now(false)).as_bytes()); // one write, threads share the file
    }
}

/// Owns the hardware. Lives on its own thread, so a stuck BIOS call never freezes the window.
struct App {
    v: View,
    bios: Option<Bios>,
    /// Do not hammer a WMI service that is down.
    retry_at: Instant,
    /// The connection was replaced: settings must be re-applied.
    stale: bool,
    nvml: Option<Nvml>,
    cfg_path: PathBuf,
    cpu_prev: (u64, u64),
    last_assert: Instant,
    last_restore: Instant,
    log: Option<(String, fs::File)>,
}

impl App {
    fn new() -> R<Self> {
        let cfg_path = std::env::current_exe()?.with_file_name("omen.cfg");
        let now = Instant::now();
        Ok(App {
            v: View::new(&cfg_path),
            bios: None,
            retry_at: now,
            stale: true,
            nvml: Nvml::init().ok(),
            cfg_path,
            cpu_prev: cpu_times(),
            last_assert: now,
            last_restore: now,
            log: None,
        })
    }

    fn save(&self) {
        self.v.cfg.save(&self.cfg_path);
    }

    /// The only way to the BIOS. WMI drops connections (its host gets killed on a memory
    /// quota, the service restarts), so on an error reconnect and try once more.
    fn call(&mut self, cmd: u32, payload: &[u8]) -> Option<(u32, Vec<u8>)> {
        for _ in 0..2 {
            if self.bios.is_none() {
                if Instant::now() < self.retry_at {
                    return None;
                }
                match Bios::open() {
                    Ok(b) => {
                        journal("BIOS: подключено");
                        (self.bios, self.stale, self.v.connected) = (Some(b), true, true);
                    }
                    Err(e) => {
                        if self.v.connected {
                            journal(&format!("BIOS: не подключиться: {e}"));
                        }
                        self.v.connected = false;
                        self.retry_at = Instant::now() + Duration::from_secs(2);
                        return None;
                    }
                }
            }
            let t0 = Instant::now();
            let r = self.bios.as_ref()?.call(cmd, payload);
            if t0.elapsed() > Duration::from_secs(2) {
                journal(&format!("BIOS: вызов {cmd:#x} занял {:.1} с", t0.elapsed().as_secs_f32()));
            }
            match r {
                Ok(r) => return Some(r),
                Err(e) => {
                    journal(&format!("BIOS: вызов {cmd:#x}: {e}; переподключаюсь"));
                    self.bios = None;
                }
            }
        }
        None
    }

    fn ok(&mut self, cmd: u32, payload: &[u8]) -> bool {
        matches!(self.call(cmd, payload), Some((0, _)))
    }
    fn set_levels(&mut self, a: u8, b: u8) -> bool {
        self.ok(0x2E, &[a, b, 0, 0])
    }
    fn set_max(&mut self, on: bool) -> bool {
        self.ok(0x27, &[on as u8, 0, 0, 0])
    }
    fn set_perf(&mut self, i: usize) -> bool {
        self.ok(0x1A, &[0xFF, MODES[i].1, 0, 0])
    }
    fn read_tgp(&mut self) {
        self.v.tgp = self.call(0x21, &[0, 0, 0, 0]).and_then(|r| r.1.first().map(|&b| b == 1));
    }
    fn write_tgp(&mut self, on: bool) {
        self.ok(0x22, &[on as u8, 0, 1, 0]);
        std::thread::sleep(Duration::from_millis(700)); // readback lags the write
        self.read_tgp();
    }

    fn hold(&mut self) -> bool {
        self.last_assert = Instant::now();
        self.v.target().is_none_or(|(a, b)| self.set_levels(a, b))
    }

    fn set_manual(&mut self, (f1, f2): (u8, u8)) {
        self.v.forced = false;
        (self.v.cfg.manual, self.v.cfg.f1, self.v.cfg.f2) = (true, f1, f2);
        self.save();
        if self.hold() {
            self.v.say(format!("Уставка {} / {} об/мин", f1 as u32 * 100, f2 as u32 * 100), CYAN);
        } else {
            self.v.say("BIOS не принял скорость, повторю", RED);
        }
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Auto => {
                (self.v.forced, self.v.cfg.manual) = (false, false);
                self.save();
                self.release();
                self.v.say("Управление отдано BIOS", CYAN);
            }
            Act::Pct(p) => self.set_manual(self.v.preset(p)),
            Act::Nudge(d) => {
                let (a, b) = self.v.target().unwrap_or((HW_MIN, HW_MIN));
                let step = |x: u8| x.saturating_add_signed(d).clamp(HW_MIN, HW_MAX);
                self.set_manual((step(a), step(b)));
            }
            Act::Perf => {
                let i = self.v.cfg.perf.map_or(1, |p| (p + 1) % MODES.len());
                if self.set_perf(i) {
                    self.v.cfg.perf = Some(i);
                    self.save();
                    self.v.say(format!("Режим OMEN: {}", MODES[i].0), CYAN);
                } else {
                    self.v.say("Режим не принят BIOS", RED);
                }
            }
            Act::Tgp => {
                let want = self.v.tgp != Some(true);
                self.write_tgp(want);
                if self.v.tgp == Some(want) {
                    self.v.cfg.tgp = Some(want);
                    self.save();
                    self.v.say(if want { "TGP: повышенный (до ~98 Вт)" } else { "TGP: базовый (80 Вт)" }, CYAN);
                } else {
                    self.v.say("BIOS не принял смену TGP", RED);
                }
            }
            Act::Log => self.toggle_log(),
            Act::Restore => {
                journal("Сон или смена питания: применяю настройки заново");
                self.stale = true;
            }
            Act::Quit => {
                if !self.v.overheated {
                    self.release();
                }
            }
        }
    }

    fn release(&mut self) {
        self.set_max(false);
        self.set_levels(0, 0);
    }

    fn toggle_log(&mut self) {
        if let Some((name, _)) = self.log.take() {
            self.v.say(format!("Сохранён {name}"), YELLOW);
        } else {
            let name = format!("omen-log-{}.csv", now(true));
            let path = self.cfg_path.with_file_name(&name);
            let fresh = !path.exists();
            match fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(mut f) => {
                    if fresh {
                        let _ =
                            writeln!(f, "time,cpu_c,gpu_c,gpu_w,gpu_mhz,gpu_util,cpu_load,ram_gb,fan1_rpm,fan2_rpm");
                    }
                    self.v.say(format!("Пишу в {name}"), GREEN);
                    self.log = Some((name, f));
                }
                Err(e) => self.v.say(format!("Лог не открылся: {e}"), RED),
            }
        }
        self.v.logging = self.log.is_some();
    }

    /// Re-apply the saved choices, exactly what restarting the program would do.
    /// Perf/TGP only if the user ever set them.
    fn restore(&mut self) {
        self.stale = false;
        self.last_restore = Instant::now();
        if let Some(p) = self.v.cfg.perf {
            self.set_perf(p); // cannot be read back, so just repeat it
        }
        self.read_tgp();
        if let (Some(want), Some(is)) = (self.v.cfg.tgp, self.v.tgp)
            && is != want
        {
            journal("BIOS сбросил TGP, возвращаю");
            self.write_tgp(want);
        }
        self.hold();
    }

    /// Once a second. Returns true when the overheat guard has just kicked in.
    fn tick(&mut self, visible: bool) -> bool {
        self.v.t = self.call(0x23, &[]).and_then(|r| r.1.first().map(|&b| b as i32));
        self.v.lv = self.call(0x2D, &[]).and_then(|r| Some((*r.1.first()?, *r.1.get(1)?)));
        let cur = cpu_times();
        let (di, dt) = (cur.0 - self.cpu_prev.0, cur.1 - self.cpu_prev.1);
        self.v.load = (dt > 0).then(|| 100.0 * (1.0 - di as f32 / dt as f32));
        self.cpu_prev = cur;
        self.v.ram = ram();
        // in the tray nobody looks at the GPU, so do not keep it awake
        let want_gpu = visible || self.log.is_some();
        self.v.gpu = if want_gpu { read_gpu(&self.nvml) } else { None };
        self.write_log();

        let hot = self.v.t.is_some_and(|t| t >= GUARD_C) && !self.v.forced;
        if hot {
            journal("Перегрев: кулеры на максимум (FanMax до перезагрузки)");
            // FanMax survives this process dying; a machine at 90 C stays loud
            self.set_max(true);
            (self.v.forced, self.v.overheated) = (true, true);
            self.hold();
            self.v.say(format!("ЗАЩИТА: {GUARD_C}°C - кулеры на максимум"), RED);
        } else if self.bios.is_some() && (self.stale || self.last_restore.elapsed() >= REFRESH) {
            if want_gpu && self.v.gpu.is_none() {
                self.nvml = Nvml::init().ok(); // driver update or reset
            }
            self.restore();
        } else if let Some(want) = self.v.target()
            && (self.v.lv.is_some_and(|l| l != want) || self.last_assert.elapsed() >= KEEPALIVE)
        {
            self.hold(); // the BIOS reclaims the fans in < 5 s
        }
        hot
    }

    fn write_log(&mut self) {
        let Some((_, f)) = &mut self.log else { return };
        let o = |v: Option<String>| v.unwrap_or_default();
        let (v, g) = (&self.v, self.v.gpu.as_ref());
        let _ = writeln!(
            f,
            "{},{},{},{},{},{},{},{:.2},{},{}",
            now(false),
            o(v.t.map(|x| x.to_string())),
            o(g.map(|g| g.t.to_string())),
            o(g.map(|g| format!("{:.1}", g.w))),
            o(g.map(|g| g.mhz.to_string())),
            o(g.map(|g| g.util.to_string())),
            o(v.load.map(|x| format!("{x:.0}"))),
            v.ram.0,
            o(v.lv.map(|l| (l.0 as u32 * 100).to_string())),
            o(v.lv.map(|l| (l.1 as u32 * 100).to_string())),
        );
    }
}

// ---------------------------------------------------------------------- worker
/// Handle the window keeps. Dropping it (replacing a hung worker) ends the old thread
/// as soon as its stuck call returns, without touching the queue it left behind.
struct Worker {
    tx: Sender<Act>,
    view: Arc<Mutex<View>>,
    visible: Arc<AtomicBool>,
    beat: Arc<AtomicU32>,
    alive: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.alive.store(false, Relaxed);
    }
}

/// `notify(hot)` is called after every published step, `hot` when the guard kicked in.
fn spawn_worker(visible: bool, notify: impl Fn(bool) + Send + 'static) -> R<Worker> {
    let first = View::new(&std::env::current_exe()?.with_file_name("omen.cfg"));
    let (tx, rx) = mpsc::channel();
    let w = Worker {
        tx,
        view: Arc::new(Mutex::new(first)),
        visible: Arc::new(AtomicBool::new(visible)),
        beat: Arc::default(),
        alive: Arc::new(AtomicBool::new(true)),
    };
    let (view, visible, beat) = (w.view.clone(), w.visible.clone(), w.beat.clone());
    let alive = w.alive.clone();
    std::thread::spawn(move || {
        // WMI connections are bound to the thread that opened them
        let Ok(mut app) = App::new() else { return };
        loop {
            let hot = app.tick(visible.load(Relaxed));
            if !alive.load(Relaxed) {
                return;
            }
            *view.lock().unwrap() = app.v.clone();
            beat.fetch_add(1, Relaxed);
            notify(hot);
            match rx.recv_timeout(POLL) {
                Ok(a) => {
                    app.act(a);
                    app.v.done += 1;
                    if a == Act::Quit {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    Ok(w)
}

fn main() {
    let has = |f: &str| std::env::args().any(|a| a == f);
    if has("--autostart") && !ui::set_autorun(true) {
        ui::fatal("Не удалось включить автозапуск.");
    }
    if let Err(e) = ui::run(has("--tray")) {
        ui::fatal(&e.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_stay_in_usable_range() {
        assert_eq!(pct_to_level(0, 57), HW_MIN);
        assert_eq!(pct_to_level(100, 57), 57);
        assert_eq!(pct_to_level(100, 60), HW_MAX);
        assert!((0..=100).all(|p| (HW_MIN..=HW_MAX).contains(&pct_to_level(p, 59))));
    }

    #[test]
    fn cfg_roundtrip_and_clamp() {
        let p = std::env::temp_dir().join("omen-test.cfg");
        fs::write(&p, "mode=manual\nfan1=5\nfan2=99\nperf=Cool\ntgp=1\n").unwrap();
        let c = Cfg::load(&p);
        assert!(c.manual && c.f1 == HW_MIN && c.f2 == HW_MAX && c.perf == Some(2) && c.tgp == Some(true));
        c.save(&p);
        let d = Cfg::load(&p);
        assert!(d.manual && d.f1 == c.f1 && d.f2 == c.f2 && d.perf == c.perf && d.tgp == c.tgp);
        let _ = fs::remove_file(p);
    }
}
