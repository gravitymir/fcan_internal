//! Пересчёт отсчётов АЦП в вольты на щупах.
//!
//! Тракт (nodes/volt/README.md): V_out - V_ref = V_in * 18k / 470k, то есть
//! V_in = (V_out - V_ref) * 470/18 = (V_out - V_ref) * 26.11. Опора 1.65 В
//! меряется вторым каналом, а не считается идеальной: берётся разность.
//! Шкала АЦП - VDDA, а это +3V3 от LDO с допуском в проценты, поэтому VDDA
//! меряется по внутренней опоре VREFINT с заводской калибровкой.

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use embassy_stm32::flash::{Blocking, Flash};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use fcan::{VoltSample, WireKind, WireReport, volt_flag};

/// Плечи дифусилителя: R1 = R2 = 470 кОм, R3 = R4 = 18 кОм.
const R_IN: i64 = 470;
const R_FB: i64 = 18;
const FULL: i64 = 4095;
/// Заводская калибровка VREFINT: отсчёт при VDDA = 3.0 В (RM0444, DS G0B1).
const VREFINT_CAL: *const u16 = 0x1FFF_75AA as *const u16;
const VREFINT_CAL_MV: i64 = 3000;
/// Ближе к краю шкалы выход ОУ уже не линеен (LMV358 rail-to-rail, но не до нуля).
const RAIL_MARGIN: u32 = 40;

static LATEST: Mutex<CriticalSectionRawMutex, Cell<VoltSample>> =
    Mutex::new(Cell::new(VoltSample { seq: 0, flags: volt_flag::NO_ZERO, mv: 0, vref_mv: 0, samples: 0 }));
/// Показание до вычитания нуля, мВ - его и запоминает `set_zero`.
static RAW_MV: AtomicI32 = AtomicI32::new(0);
/// Смещение нуля, мВ (LMV358 до 7 мВ на выходе - до 0.18 В на входе). Хранится
/// в последней странице флеша (`SETTINGS`) и читается при старте.
static ZERO_MV: AtomicI32 = AtomicI32::new(0);
static ZERO_SET: AtomicBool = AtomicBool::new(false);
static WIRE: Mutex<CriticalSectionRawMutex, Cell<WireReport>> = Mutex::new(Cell::new(WireReport {
    kind: WireKind::Unknown,
    flags: 0,
    mean_mv: 0,
    low_mv: 0,
    high_mv: 0,
    rate: 0,
    duty: 0,
}));

/// Пересчёт одного отсчёта выхода в мВ на щупах - для осциллограммы, где
/// опору мерить каждый раз некогда: берётся из последнего усреднения.
#[derive(Clone, Copy)]
pub struct Scale {
    /// Опора в отсчётах, x16.
    ref_x16: i32,
    /// мВ на щупах на отсчёт, x1024.
    k: i32,
    zero: i32,
}

impl Scale {
    pub fn new(sum_ref: u32, n: u32, vrefint: u16) -> Self {
        let vdda = vdda_mv(vrefint);
        Scale {
            ref_x16: (sum_ref as i64 * 16 / n.max(1) as i64) as i32,
            k: (vdda * R_IN * 1024 / (FULL * R_FB)) as i32,
            zero: ZERO_MV.load(Ordering::Relaxed),
        }
    }

    /// Отсчёт -> мВ. Без переполнения: 4095 * 16 * ~21600 < 2^31.
    pub fn mv(&self, raw: u16) -> i32 {
        (((raw as i32) * 16 - self.ref_x16) * self.k >> 14) - self.zero
    }
}

/// Последняя страница флеша - настройки узла; memory.x её прошивке не отдаёт.
const SETTINGS: u32 = 0x1_F800;
const FLASH_BASE: u32 = 0x0800_0000;
const PAGE: u32 = 2048;
/// Запись нуля: метка, ноль, его инверсия (страница стёрта не до конца или
/// запись оборвалась - не совпадёт), версия формата. 16 байт - два двойных слова.
const ZERO_TAG: u32 = u32::from_le_bytes(*b"ZERO");
const ZERO_FORMAT: u32 = 1;

static FLASH: Mutex<CriticalSectionRawMutex, RefCell<Option<Flash<'static, Blocking>>>> = Mutex::new(RefCell::new(None));

/// При старте: отдать флеш и прочитать сохранённый ноль.
pub fn init(flash: Flash<'static, Blocking>) {
    let mut w = [0u32; 4];
    for (i, v) in w.iter_mut().enumerate() {
        // флеш отображён в память - читаем прямо
        *v = unsafe { core::ptr::read_volatile((FLASH_BASE + SETTINGS + 4 * i as u32) as *const u32) };
    }
    if w[0] == ZERO_TAG && w[1] == !w[2] && w[3] == ZERO_FORMAT {
        ZERO_MV.store(w[1] as i32, Ordering::Relaxed);
        ZERO_SET.store(true, Ordering::Relaxed);
    }
    FLASH.lock(|f| *f.borrow_mut() = Some(flash));
}

/// Стереть страницу и записать ноль. Пока стирается (~22 мс) ядро стоит:
/// код тоже во флеше, а банк у G0B1CB один.
fn save_zero(mv: i32) -> bool {
    let mut rec = [0u8; 16];
    for (i, v) in [ZERO_TAG, mv as u32, !(mv as u32), ZERO_FORMAT].iter().enumerate() {
        rec[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    FLASH.lock(|f| {
        let mut f = f.borrow_mut();
        let Some(f) = f.as_mut() else { return false };
        f.blocking_erase(SETTINGS, SETTINGS + PAGE).is_ok() && f.blocking_write(SETTINGS, &rec).is_ok()
    })
}

pub fn set_wire(w: WireReport) {
    WIRE.lock(|c| c.set(w));
}

pub fn wire() -> WireReport {
    WIRE.lock(|c| c.get())
}

/// VDDA в мВ по отсчёту VREFINT.
fn vdda_mv(vrefint: u16) -> i64 {
    let cal = unsafe { core::ptr::read_volatile(VREFINT_CAL) } as i64;
    if vrefint == 0 || cal == 0 {
        return 3300;
    }
    VREFINT_CAL_MV * cal / vrefint as i64
}

/// Суммы `n` отсчётов выхода и опоры, отсчёт VREFINT -> измерение.
pub fn update(seq: u8, sum_out: u32, sum_ref: u32, n: u32, vrefint: u16) -> VoltSample {
    let vdda = vdda_mv(vrefint);
    let n64 = n as i64;
    let diff = sum_out as i64 - sum_ref as i64;
    let raw = (diff * vdda * R_IN / (FULL * n64 * R_FB)) as i32;
    RAW_MV.store(raw, Ordering::Relaxed);

    let mut flags = 0;
    let avg_out = sum_out / n.max(1);
    if avg_out < RAIL_MARGIN || avg_out > FULL as u32 - RAIL_MARGIN {
        flags |= volt_flag::OVER;
    }
    if !ZERO_SET.load(Ordering::Relaxed) {
        flags |= volt_flag::NO_ZERO;
    }
    let s = VoltSample {
        seq,
        flags,
        mv: raw - ZERO_MV.load(Ordering::Relaxed),
        vref_mv: (sum_ref as i64 * vdda / (FULL * n64)) as u16,
        samples: n as u16,
    };
    LATEST.lock(|c| c.set(s));
    s
}

pub fn latest() -> VoltSample {
    LATEST.lock(|c| c.get())
}

/// Щупы замкнуты: текущее показание - это ноль. `true` - записан во флеш.
pub fn set_zero() -> bool {
    let mv = RAW_MV.load(Ordering::Relaxed);
    ZERO_MV.store(mv, Ordering::Relaxed);
    ZERO_SET.store(true, Ordering::Relaxed);
    save_zero(mv)
}
