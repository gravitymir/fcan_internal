//! Настройки узла в последней странице флеша: ноль вольтметра и адрес на шине.
//!
//! memory.x эту страницу прошивке не отдаёт, fcan-flash её не стирает - она
//! переживает и сброс, и перепрошивку по шине. Каждая настройка - запись из
//! 16 байт (два двойных слова, флеш G0 пишется ими): метка, значение, его
//! инверсия, номер формата. Страница стёрта не до конца или запись оборвалась -
//! инверсия не сойдётся, и настройка считается не заданной.

use core::cell::{Cell, RefCell};

use embassy_stm32::flash::{Blocking, Flash};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;

const SETTINGS: u32 = 0x1_F800;
const FLASH_BASE: u32 = 0x0800_0000;
const PAGE: u32 = 2048;
const FORMAT: u32 = 1;

/// Записи по порядку в странице: метка.
const ZERO: u32 = u32::from_le_bytes(*b"ZERO");
const ADDR: u32 = u32::from_le_bytes(*b"ADDR");
const RECORDS: [u32; 2] = [ZERO, ADDR];

#[derive(Clone, Copy, Default)]
pub struct Settings {
    /// Смещение нуля вольтметра, мВ.
    pub zero_mv: Option<i32>,
    /// Адрес на шине; нет - адрес по умолчанию для вида узла.
    pub addr: Option<u8>,
}

static CURRENT: Mutex<CriticalSectionRawMutex, Cell<Settings>> =
    Mutex::new(Cell::new(Settings { zero_mv: None, addr: None }));
static FLASH: Mutex<CriticalSectionRawMutex, RefCell<Option<Flash<'static, Blocking>>>> = Mutex::new(RefCell::new(None));

fn read(slot: usize) -> Option<u32> {
    let mut w = [0u32; 4];
    for (i, v) in w.iter_mut().enumerate() {
        // флеш отображён в память - читаем прямо
        let a = FLASH_BASE + SETTINGS + 16 * slot as u32 + 4 * i as u32;
        *v = unsafe { core::ptr::read_volatile(a as *const u32) };
    }
    (w[0] == RECORDS[slot] && w[1] == !w[2] && w[3] == FORMAT).then_some(w[1])
}

/// При старте: отдать флеш и прочитать настройки.
pub fn init(flash: Flash<'static, Blocking>) -> Settings {
    let s = Settings {
        zero_mv: read(0).map(|v| v as i32),
        addr: read(1).map(|v| v as u8).filter(|&a| fcan::node::assignable(a)),
    };
    CURRENT.lock(|c| c.set(s));
    FLASH.lock(|f| *f.borrow_mut() = Some(flash));
    s
}

pub fn get() -> Settings {
    CURRENT.lock(|c| c.get())
}

/// Поменять и записать всю страницу. Пока стирается (~22 мс), ядро стоит: код
/// тоже во флеше, а банк у G0B1CB один. `false` - во флеш не записано (в ОЗУ
/// новое значение всё равно действует до сброса).
pub fn update(f: impl FnOnce(&mut Settings)) -> bool {
    let mut s = get();
    f(&mut s);
    CURRENT.lock(|c| c.set(s));

    let mut page = [0xFFu8; 32];
    let values = [s.zero_mv.map(|v| v as u32), s.addr.map(|a| a as u32)];
    for (slot, v) in values.iter().enumerate() {
        let Some(v) = *v else { continue };
        for (i, w) in [RECORDS[slot], v, !v, FORMAT].iter().enumerate() {
            page[16 * slot + 4 * i..16 * slot + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    }
    FLASH.lock(|f| {
        let mut f = f.borrow_mut();
        let Some(f) = f.as_mut() else { return false };
        if f.blocking_erase(SETTINGS, SETTINGS + PAGE).is_err() {
            return false;
        }
        // незаданную запись не пишем: стёртое и так 0xFF
        values
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_some())
            .all(|(slot, _)| f.blocking_write(SETTINGS + 16 * slot as u32, &page[16 * slot..16 * slot + 16]).is_ok())
    })
}
