//! Переход в ПЗУ-загрузчик STM32G0B1 (AN2606: системная память с 0x1FFF0000).
//!
//! Прыгать прямо из работающей прошивки нельзя: такты, прерывания и FDCAN
//! настроены под неё, а загрузчик ждёт кристалл как после сброса. Поэтому -
//! в два шага: запомнить просьбу в ОЗУ, которое сброс не трогает, сбросить
//! кристалл и первым делом в `main`, до настройки железа, уйти в загрузчик.

use core::mem::MaybeUninit;
use core::ptr::{addr_of_mut, read_volatile, write_volatile};

const SYSTEM_MEMORY: u32 = 0x1FFF_0000;
const MAGIC: u32 = 0xB007_10AD;

/// `.uninit` cortex-m-rt не обнуляет при старте - значение переживает программный сброс.
#[unsafe(link_section = ".uninit.BOOT_REQUEST")]
static mut BOOT_REQUEST: MaybeUninit<u32> = MaybeUninit::uninit();

pub fn request_and_reset() -> ! {
    unsafe { write_volatile(addr_of_mut!(BOOT_REQUEST).cast::<u32>(), MAGIC) };
    cortex_m::peripheral::SCB::sys_reset()
}

pub fn enter_if_requested() {
    let p = addr_of_mut!(BOOT_REQUEST).cast::<u32>();
    if unsafe { read_volatile(p) } != MAGIC {
        return;
    }
    // гасим сразу: если загрузчик сам сбросит кристалл, вернёмся в прошивку, а не в петлю
    unsafe {
        write_volatile(p, 0);
        cortex_m::asm::bootload(SYSTEM_MEMORY as *const u32)
    }
}
