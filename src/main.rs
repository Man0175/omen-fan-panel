//! omen - fan / power / telemetry panel for HP OMEN 15-dh (Rust port of omen-tui.ps1).
//!
//! HP BIOS WMI: root\wmi:hpqBIntM.hpqBIOSInt128, Command 0x20008
//!   0x1A write perf mode {0xFF, mode, 0, 0}     0x23 read board sensor (C)
//!   0x21 read GPU cfg (needs 4-byte input)      0x27 write FanMax flag
//!   0x22 write GPU cfg {tgp, ppab, dstate, 0}   0x2D read / 0x2E write fan levels (RPM/100)
//! hpqBData must be exactly Size bytes; reads with no payload use Size=0 + 128-byte buffer.
//!
//! Measured on this machine:
//!   * no tachometer - fan numbers are the commanded setpoint, not a measurement
//!   * BIOS reclaims the fans in < 5 s -> keepalive re-asserts the setpoint
//!   * usable levels 21..60; 0 = BIOS curve; 1..20 stall the fans
//!   * FanMax is a one-way latch (only a reboot clears it) -> last resort only
//!   * 0x23 is NOT the CPU package: 2700 logged samples never passed 63 C and ignored
//!     90 % load spikes. The GPU sensor (NVML) is the one the guard can really trust.

#![windows_subsystem = "windows"]

mod ui;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use nvml_wrapper::{
    Nvml,
    enum_wrappers::device::{Clock, TemperatureSensor},
    error::NvmlError,
};
use windows::Win32::{
    Foundation::FILETIME,
    System::{
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        SystemInformation::{GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use wmi::{IWbemClassWrapper, Variant, WMIConnection};

use ui::{CYAN, GREEN, GREY, RED, YELLOW};

type R<T> = Result<T, Box<dyn std::error::Error>>;

const HW_MIN: u8 = 21;
const HW_MAX: u8 = 60;
/// Default guard limits; `guard_cpu` / `guard_gpu` in the config override them.
const GUARD_CPU: u8 = 70;
const GUARD_GPU: u8 = 85;
const KEEPALIVE: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_secs(1);
/// Repeat perf mode + TGP + levels: the BIOS drops them silently (charger, sleep).
const REFRESH: Duration = Duration::from_secs(60);
const NVML_RETRY: Duration = Duration::from_secs(10);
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
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// The BIOS curve is in charge.
    Auto,
    Manual,
    /// Our own curve, see `curve_pct`.
    Curve,
}

/// Last user choices, restored on start. None = never touched, leave BIOS as is.
#[derive(Clone)]
struct Cfg {
    mode: Mode,
    f1: u8,
    f2: u8,
    perf: Option<usize>,
    tgp: Option<bool>,
    ceil1: u8,
    ceil2: u8,
    guard_cpu: u8,
    guard_gpu: u8,
}

impl Cfg {
    fn load(path: &Path) -> Self {
        let mut c = Cfg {
            mode: Mode::Auto,
            f1: HW_MIN,
            f2: HW_MIN,
            perf: None,
            tgp: None,
            ceil1: 57,
            ceil2: 59,
            guard_cpu: GUARD_CPU,
            guard_gpu: GUARD_GPU,
        };
        // Notepad may save a BOM, which would hide the first key
        for line in fs::read_to_string(path).unwrap_or_default().trim_start_matches('\u{feff}').lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let n = v.parse::<u8>().ok();
            match k {
                "mode" => {
                    c.mode = match v {
                        "manual" => Mode::Manual,
                        "curve" => Mode::Curve,
                        _ => Mode::Auto,
                    }
                }
                "guard_cpu" => c.guard_cpu = n.unwrap_or(c.guard_cpu),
                "guard_gpu" => c.guard_gpu = n.unwrap_or(c.guard_gpu),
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
        (c.guard_cpu, c.guard_gpu) = (c.guard_cpu.clamp(50, 95), c.guard_gpu.clamp(50, 95));
        c
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let mode = match self.mode {
            Mode::Auto => "auto",
            Mode::Manual => "manual",
            Mode::Curve => "curve",
        };
        let mut s = format!(
            "mode={mode}\nfan1={}\nfan2={}\nceil1={}\nceil2={}\nguard_cpu={}\nguard_gpu={}\n",
            self.f1, self.f2, self.ceil1, self.ceil2, self.guard_cpu, self.guard_gpu
        );
        if let Some(p) = self.perf {
            s += &format!("perf={}\n", MODES[p].0);
        }
        if let Some(t) = self.tgp {
            s += &format!("tgp={}\n", t as u8);
        }
        let tmp = path.with_extension("tmp"); // a crash mid-write must not eat the config
        fs::write(&tmp, s)?;
        fs::rename(tmp, path)
    }
}

// ------------------------------------------------------------------- telemetry
#[derive(Clone)]
struct Gpu {
    t: u32,
    w: Option<f32>,
    mhz: Option<u32>,
    util: Option<u32>,
}

/// Only the temperature is essential: the guard and the curve depend on it.
fn read_gpu(nvml: &Nvml) -> Result<Gpu, NvmlError> {
    let d = nvml.device_by_index(0)?;
    Ok(Gpu {
        t: d.temperature(TemperatureSensor::Gpu)?,
        w: d.power_usage().ok().map(|w| w as f32 / 1000.0),
        mhz: d.clock_info(Clock::SM).ok(),
        util: d.utilization_rates().ok().map(|u| u.gpu),
    })
}

/// On mains power? Unknown counts as yes.
fn on_ac() -> bool {
    let mut p = SYSTEM_POWER_STATUS::default();
    let _ = unsafe { GetSystemPowerStatus(&mut p) };
    p.ACLineStatus != 0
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

// ---------------------------------------------------------------- fan decisions
#[derive(PartialEq, Debug)]
enum Verdict {
    Keep,
    /// Fans to the ceiling. Reversible.
    Force,
    /// The ceiling did not help: FanMax, until reboot.
    Latch,
    /// Cooled down, back to what the user chose.
    Release,
}

/// Overheat guard, stepped once per poll (1 s).
#[derive(Default)]
struct Guard {
    hot: u8,
    cool: u8,
    held: u8,
}

impl Guard {
    /// `over`: degrees above the limit, worst sensor. None = nothing readable.
    fn step(&mut self, over: Option<i32>, forced: bool) -> Verdict {
        let Some(over) = over else { return Verdict::Keep };
        if !forced {
            // one bad sample must not trigger it
            self.hot = if over >= 0 { self.hot + 1 } else { 0 };
            if self.hot >= 3 {
                *self = Guard::default();
                return Verdict::Force;
            }
            return Verdict::Keep;
        }
        self.held = self.held.saturating_add(1);
        self.cool = if over <= -10 { self.cool + 1 } else { 0 };
        if self.cool >= 60 {
            *self = Guard::default();
            Verdict::Release
        } else if self.held >= 30 && over >= 5 {
            Verdict::Latch
        } else {
            Verdict::Keep
        }
    }
}

/// Fan curve in percent: GPU 50..80 C or board 45..65 C maps to 0..100, the hotter one wins.
fn curve_pct(gpu: Option<i32>, board: Option<i32>) -> Option<u32> {
    let ramp = |t: i32, lo: i32, hi: i32| ((t - lo) * 100 / (hi - lo)).clamp(0, 100) as u32;
    gpu.map(|t| ramp(t, 50, 80)).max(board.map(|t| ramp(t, 45, 65)))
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
    latched: bool,
    /// What our curve asks for now, percent.
    curve: u32,
    logging: bool,
    msg: (String, u32, Instant),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Auto,
    Curve,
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
    fn new() -> Self {
        View {
            cfg: Cfg::load(&cfg_path()),
            connected: true,
            t: None,
            lv: None,
            gpu: None,
            load: None,
            ram: ram(),
            tgp: None,
            forced: false,
            latched: false,
            curve: 50,
            logging: false,
            msg: (String::new(), GREY, Instant::now()),
        }
    }

    /// Levels we are holding, or None when the BIOS curve is in charge.
    fn target(&self) -> Option<(u8, u8)> {
        match self.cfg.mode {
            _ if self.forced => Some((self.cfg.ceil1, self.cfg.ceil2)),
            Mode::Auto => None,
            Mode::Manual => Some((self.cfg.f1, self.cfg.f2)),
            Mode::Curve => Some(self.preset(self.curve)),
        }
    }

    fn preset(&self, p: u32) -> (u8, u8) {
        (pct_to_level(p, self.cfg.ceil1), pct_to_level(p, self.cfg.ceil2))
    }

    /// Levels one +/- step away. From auto it starts at what the BIOS runs now.
    fn nudged(&self, d: i8) -> (u8, u8) {
        let (a, b) = self.target().or(self.lv).unwrap_or((HW_MIN, HW_MIN));
        let step = |x: u8, ceil: u8| x.saturating_add_signed(d).clamp(HW_MIN, ceil);
        (step(a, self.cfg.ceil1), step(b, self.cfg.ceil2))
    }

    /// Degrees above the guard limit, worst sensor.
    fn over(&self) -> Option<i32> {
        let cpu = self.t.map(|t| t - self.cfg.guard_cpu as i32);
        cpu.max(self.gpu.as_ref().map(|g| g.t as i32 - self.cfg.guard_gpu as i32))
    }

    fn say(&mut self, s: impl Into<String>, c: u32) {
        self.msg = (s.into(), c, Instant::now() + Duration::from_secs(5));
    }

    fn tip(&self) -> String {
        let t = self.t.map_or("н/д".into(), |t| format!("{t}°C"));
        let f = self.lv.map_or("н/д".into(), |l| format!("{}/{}", l.0 as u32 * 100, l.1 as u32 * 100));
        let m = match self.cfg.mode {
            _ if self.forced => "защита",
            Mode::Auto => "авто",
            Mode::Manual => "ручной",
            Mode::Curve => "кривая",
        };
        format!("OMEN  плата {t}\nКулеры {f} ({m})")
    }

    /// (rect x,y,w,h in logical px, label, action, highlighted)
    fn buttons(&self) -> Vec<([i32; 4], String, Act, bool)> {
        let mut v = vec![([12, 84, 46, 24], "Авто".into(), Act::Auto, self.target().is_none())];
        for i in 0..5 {
            let p = (i as u32 + 1) * 20;
            let on = self.cfg.mode != Mode::Curve && self.target() == Some(self.preset(p));
            v.push(([62 + i * 39, 84, 36, 24], format!("{p}%"), Act::Pct(p), on));
        }
        v.push(([257, 84, 24, 24], "−".into(), Act::Nudge(-1), false));
        v.push(([284, 84, 24, 24], "+".into(), Act::Nudge(1), false));
        let perf = self.cfg.perf.map_or("режим ?", |p| MODES[p].0);
        v.push(([12, 113, 56, 24], "Кривая".into(), Act::Curve, self.cfg.mode == Mode::Curve && !self.forced));
        v.push(([72, 113, 88, 24], perf.into(), Act::Perf, false));
        let tgp = match self.tgp {
            Some(true) => "TGP: выс.",
            Some(false) => "TGP: базов.",
            None => "TGP: н/д",
        };
        v.push(([164, 113, 76, 24], tgp.into(), Act::Tgp, self.tgp == Some(true)));
        v.push(([244, 113, 64, 24], "Запись".into(), Act::Log, self.logging));
        v
    }
}

fn cfg_path() -> PathBuf {
    ui::data_dir().join("omen.cfg")
}

/// Event journal next to the config, for "it stopped working" questions.
fn journal(s: &str) {
    let p = ui::data_dir().join("omen.log");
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
    nvml: Result<Nvml, NvmlError>,
    nvml_retry: Instant,
    gpu_lost: bool,
    guard: Guard,
    cpu_prev: (u64, u64),
    last_assert: Instant,
    last_restore: Instant,
    log: Option<(String, fs::File)>,
}

impl App {
    fn new() -> Self {
        let now = Instant::now();
        App {
            v: View::new(),
            bios: None,
            retry_at: now,
            stale: true,
            nvml: Nvml::init(),
            nvml_retry: now,
            gpu_lost: false,
            guard: Guard::default(),
            cpu_prev: cpu_times(),
            last_assert: now,
            last_restore: now,
            log: None,
        }
    }

    /// Call after `say`: a failure has to be the message that stays.
    fn save(&mut self) {
        if let Err(e) = self.v.cfg.save(&cfg_path()) {
            journal(&format!("Настройки не сохранились: {e}"));
            self.v.say(format!("Настройки не сохранились: {e}"), RED);
        }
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
    /// Data of a successful read.
    fn read(&mut self, cmd: u32, payload: &[u8]) -> Option<Vec<u8>> {
        self.call(cmd, payload).filter(|r| r.0 == 0).map(|r| r.1)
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
        self.v.tgp = self.read(0x21, &[0, 0, 0, 0]).and_then(|d| d.first().map(|&b| b == 1));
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
        (self.v.cfg.mode, self.v.cfg.f1, self.v.cfg.f2) = (Mode::Manual, f1, f2);
        if self.hold() {
            self.v.say(format!("Уставка {} / {} об/мин", f1 as u32 * 100, f2 as u32 * 100), CYAN);
        } else {
            self.v.say("BIOS не принял скорость, повторю", RED);
        }
        self.save();
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Auto => {
                (self.v.forced, self.v.cfg.mode) = (false, Mode::Auto);
                self.release();
                if self.v.latched {
                    self.v.say("Максимум снимет только перезагрузка", YELLOW);
                } else {
                    self.v.say("Управление отдано BIOS", CYAN);
                }
                self.save();
            }
            Act::Curve => {
                (self.v.forced, self.v.cfg.mode) = (false, Mode::Curve);
                self.follow_curve();
                self.hold();
                self.v.say("Кривая по температуре GPU", CYAN);
                self.save();
            }
            Act::Pct(p) => self.set_manual(self.v.preset(p)),
            Act::Nudge(d) => self.set_manual(self.v.nudged(d)),
            Act::Perf => {
                let i = self.v.cfg.perf.map_or(1, |p| (p + 1) % MODES.len());
                if self.set_perf(i) {
                    self.v.cfg.perf = Some(i);
                    self.v.say(format!("Режим OMEN: {}", MODES[i].0), CYAN);
                    self.save();
                } else {
                    self.v.say("Режим не принят BIOS", RED);
                }
            }
            Act::Tgp => {
                let want = self.v.tgp != Some(true);
                self.write_tgp(want);
                if self.v.tgp == Some(want) {
                    self.v.cfg.tgp = Some(want);
                    self.v.say(if want { "TGP: повышенный (до ~98 Вт)" } else { "TGP: базовый (80 Вт)" }, CYAN);
                    self.save();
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
                if !self.v.latched && !self.v.forced {
                    self.release();
                }
            }
        }
    }

    fn release(&mut self) {
        self.set_max(false);
        self.set_levels(0, 0);
    }

    fn follow_curve(&mut self) {
        let gpu = self.v.gpu.as_ref().map(|g| g.t as i32);
        // without a reading keep the last value; ignore small drops so the fans do not hunt
        if let Some(p) = curve_pct(gpu, self.v.t)
            && (p > self.v.curve || p + 10 <= self.v.curve || p == 0)
        {
            self.v.curve = p;
        }
    }

    fn toggle_log(&mut self) {
        if let Some((name, _)) = self.log.take() {
            self.v.say(format!("Сохранён {name}"), YELLOW);
        } else {
            let name = format!("omen-log-{}.csv", now(true));
            let path = ui::data_dir().join(&name);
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

    fn poll_gpu(&mut self) {
        let r = match &self.nvml {
            Ok(n) => read_gpu(n).map_err(|e| e.to_string()),
            Err(e) => Err(format!("NVML не открылся: {e}")),
        };
        if let Err(e) = &r {
            if !self.gpu_lost {
                journal(&format!("GPU: {e}; переподключаюсь"));
            }
            if Instant::now() >= self.nvml_retry {
                self.nvml_retry = Instant::now() + NVML_RETRY;
                // NVML counts its users: close the old session first or nothing is reset
                self.nvml = Err(NvmlError::Uninitialized);
                self.nvml = Nvml::init();
            }
        } else if self.gpu_lost {
            journal("GPU: снова отвечает");
        }
        self.gpu_lost = r.is_err();
        self.v.gpu = r.ok();
    }

    /// Once a second. Returns true when the overheat guard has just kicked in.
    fn tick(&mut self, visible: bool) -> bool {
        // 0 is a glitch of this sensor, seen between two normal samples
        self.v.t = self.read(0x23, &[]).and_then(|d| d.first().map(|&b| b as i32)).filter(|&t| t > 0);
        self.v.lv = self.read(0x2D, &[]).and_then(|d| Some((*d.first()?, *d.get(1)?)));
        let cur = cpu_times();
        let (di, dt) = (cur.0 - self.cpu_prev.0, cur.1 - self.cpu_prev.1);
        self.v.load = (dt > 0).then(|| 100.0 * (1.0 - di as f32 / dt as f32));
        self.cpu_prev = cur;
        self.v.ram = ram();
        // the guard needs the GPU; only on battery in the tray let it sleep
        let want_gpu = visible || self.log.is_some() || self.v.forced || on_ac();
        if want_gpu {
            self.poll_gpu();
        } else {
            self.v.gpu = None;
        }
        self.write_log();
        if self.v.cfg.mode == Mode::Curve {
            self.follow_curve();
        }

        match self.guard.step(self.v.over(), self.v.forced) {
            Verdict::Force => {
                let gpu = self.v.gpu.as_ref().map(|g| g.t);
                journal(&format!("Перегрев: плата {:?}, GPU {gpu:?}: кулеры на максимум", self.v.t));
                self.v.forced = true;
                self.hold();
                self.v.say("ЗАЩИТА: перегрев, кулеры на максимум", RED);
                return true;
            }
            // retried every tick until the BIOS accepts it
            Verdict::Latch if !self.v.latched && self.set_max(true) => {
                journal("Не остывает: включён FanMax до перезагрузки");
                self.v.latched = true;
            }
            Verdict::Release => {
                journal("Остыло: возвращаю выбранный режим");
                self.v.forced = false;
                if self.v.target().is_none() {
                    self.release();
                }
            }
            _ => {}
        }
        if self.bios.is_some() && (self.stale || self.last_restore.elapsed() >= REFRESH) {
            self.restore();
        } else if let Some(want) = self.v.target()
            && (self.v.lv.is_some_and(|l| l != want) || self.last_assert.elapsed() >= KEEPALIVE)
        {
            self.hold(); // the BIOS reclaims the fans in < 5 s
        }
        false
    }

    fn write_log(&mut self) {
        let Some((_, f)) = &mut self.log else { return };
        let o = |v: Option<String>| v.unwrap_or_default();
        let (v, g) = (&self.v, self.v.gpu.as_ref());
        let r = writeln!(
            f,
            "{},{},{},{},{},{},{},{:.2},{},{}",
            now(false),
            o(v.t.map(|x| x.to_string())),
            o(g.map(|g| g.t.to_string())),
            o(g.and_then(|g| g.w).map(|w| format!("{w:.1}"))),
            o(g.and_then(|g| g.mhz).map(|x| x.to_string())),
            o(g.and_then(|g| g.util).map(|x| x.to_string())),
            o(v.load.map(|x| format!("{x:.0}"))),
            v.ram.0,
            o(v.lv.map(|l| (l.0 as u32 * 100).to_string())),
            o(v.lv.map(|l| (l.1 as u32 * 100).to_string())),
        );
        if let Err(e) = r {
            (self.log, self.v.logging) = (None, false);
            self.v.say(format!("Запись остановлена: {e}"), RED);
        }
    }
}

// ---------------------------------------------------------------------- worker
struct Worker {
    tx: Sender<Act>,
    view: Arc<Mutex<View>>,
    visible: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

/// A held key queues steps faster than the BIOS takes them: merge neighbours.
fn merge(q: impl Iterator<Item = Act>) -> Vec<Act> {
    let mut v: Vec<Act> = vec![];
    for a in q {
        match (v.last_mut(), a) {
            (Some(Act::Nudge(x)), Act::Nudge(y)) => *x = x.saturating_add(y),
            _ => v.push(a),
        }
    }
    v
}

/// `notify(hot)` is called after every published step, `hot` when the guard kicked in.
/// One thread for good: a stuck BIOS call blocks every other caller too, so replacing
/// the thread never helped.
fn spawn_worker(notify: impl Fn(bool) + Send + 'static) -> Worker {
    let (tx, rx) = mpsc::channel();
    let view = Arc::new(Mutex::new(View::new()));
    let visible = Arc::new(AtomicBool::new(false));
    let (view2, visible2) = (view.clone(), visible.clone());
    let thread = std::thread::spawn(move || {
        let mut app = App::new(); // WMI connections are bound to the thread that opened them
        let publish = |app: &App, hot| {
            *view2.lock().unwrap() = app.v.clone();
            notify(hot);
        };
        let mut next = Instant::now();
        loop {
            if Instant::now() >= next {
                let hot = app.tick(visible2.load(Relaxed));
                next = Instant::now() + POLL;
                publish(&app, hot);
            }
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(first) => {
                    for a in merge(std::iter::once(first).chain(rx.try_iter())) {
                        app.act(a);
                        if a == Act::Quit {
                            return;
                        }
                    }
                    publish(&app, false);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    Worker { tx, view, visible, thread }
}

fn main() {
    std::panic::set_hook(Box::new(|i| journal(&format!("Сбой: {i}"))));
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
        fs::write(&p, "\u{feff}mode=manual\nfan1=5\nfan2=99\nperf=Cool\ntgp=1\nguard_gpu=200\n").unwrap();
        let c = Cfg::load(&p);
        assert!(c.guard_gpu == 95 && c.guard_cpu == GUARD_CPU);
        assert!(c.mode == Mode::Manual && c.f1 == HW_MIN && c.f2 == HW_MAX && c.perf == Some(2) && c.tgp == Some(true));
        c.save(&p).unwrap();
        let d = Cfg::load(&p);
        assert!(d.mode == c.mode && d.f1 == c.f1 && d.f2 == c.f2 && d.perf == c.perf && d.tgp == c.tgp);
        let _ = fs::remove_file(p);
    }

    fn feed(g: &mut Guard, over: i32, forced: bool, n: usize) -> Vec<Verdict> {
        (0..n).map(|_| g.step(Some(over), forced)).filter(|v| *v != Verdict::Keep).collect()
    }

    #[test]
    fn guard_ignores_glitches_and_escalates_late() {
        let mut g = Guard::default();
        assert!(feed(&mut g, 100, false, 2).is_empty());
        assert!(feed(&mut g, -20, false, 1).is_empty());
        assert!(feed(&mut g, 0, false, 2).is_empty());
        assert_eq!(g.step(None, false), Verdict::Keep);
        assert_eq!(feed(&mut g, 0, false, 1), [Verdict::Force]);
        assert!(feed(&mut g, 5, true, 29).is_empty());
        assert_eq!(g.step(Some(5), true), Verdict::Latch);
        assert!(feed(&mut g, 4, true, 300).is_empty()); // hot but holding: no latch
        assert_eq!(feed(&mut g, -10, true, 60), [Verdict::Release]);
    }

    #[test]
    fn curve_takes_the_hotter_sensor() {
        assert_eq!(curve_pct(None, None), None);
        assert_eq!(curve_pct(Some(40), None), Some(0));
        assert_eq!(curve_pct(Some(65), Some(40)), Some(50));
        assert_eq!(curve_pct(Some(40), Some(90)), Some(100));
    }

    #[test]
    fn nudge_starts_from_bios_speed_and_respects_ceiling() {
        let mut v = View::new();
        (v.cfg.mode, v.cfg.ceil1, v.cfg.ceil2, v.lv) = (Mode::Auto, 57, 59, Some((45, 47)));
        assert_eq!(v.nudged(1), (46, 48));
        assert_eq!(v.nudged(100), (57, 59));
        v.lv = None;
        assert_eq!(v.nudged(-1), (HW_MIN, HW_MIN));
    }

    #[test]
    fn held_key_is_merged() {
        let q = [Act::Nudge(1), Act::Nudge(1), Act::Perf, Act::Nudge(-1)];
        assert_eq!(merge(q.into_iter()), [Act::Nudge(2), Act::Perf, Act::Nudge(-1)]);
    }
}
