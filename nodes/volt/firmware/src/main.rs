//! Прошивка Volt-Node: вольтметр ±43 В на внутренней шине CAN FD.
//!
//! Шина, поиск, команды, постоянное напряжение, распознавание провода по
//! осциллограмме, светодиод, переход в ПЗУ-загрузчик, ноль во флеше.
//! Протокол - lib/fw/fcan и docs/PROTOCOL.md.
#![no_std]
#![no_main]

mod boot;
mod volt;

use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::adc::{Adc, AdcChannel, AdcConfig, AnyAdcChannel, CkModePclk, Clock, SampleTime};
use embassy_stm32::can::{self, CanRx, CanTx, frame::FdFrame, frame::Header};
use embassy_stm32::gpio::OutputType;
use embassy_stm32::peripherals::{ADC1, DMA1_CH1, FDCAN1, TIM3};
use embassy_stm32::time::{Hertz, khz};
use embassy_stm32::timer::low_level::{CountingMode, OutputPolarity};
use embassy_stm32::timer::simple_pwm::{PwmPin, SimplePwm, SimplePwmChannels};
use embassy_stm32::{Peri, bind_interrupts};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Ticker, Timer};
use fcan::{Class, Command, Id, NodeInfo, Reply, Status, WireKind, node, op, volt_flag, wire_flag};
use {defmt_rtt as _, panic_probe as _};

const ME: u8 = node::VOLT;
const FW: [u8; 3] = [0, 1, 0];

bind_interrupts!(struct Irqs {
    TIM16_FDCAN_IT0 => can::IT0InterruptHandler<FDCAN1>;
    TIM17_FDCAN_IT1 => can::IT1InterruptHandler<FDCAN1>;
    DMA1_CHANNEL1 => embassy_stm32::dma::InterruptHandler<DMA1_CH1>;
});

/// Кадр на отправку: идентификатор и данные.
struct Out {
    id: Id,
    len: usize,
    data: [u8; 64],
}

impl Out {
    fn new(id: Id) -> Self {
        Out { id, len: 0, data: [0; 64] }
    }
}

static TX: Channel<CriticalSectionRawMutex, Out, 8> = Channel::new();
/// Цвет от мастера (команда LED); (0, 0, 0) - светодиод снова у прошивки.
static LED_CMD: Signal<CriticalSectionRawMutex, (u8, u8, u8)> = Signal::new();
/// Период периодических измерений, мс; 0 - не слать.
static PERIOD_MS: AtomicU16 = AtomicU16::new(0);
/// Когда последний раз слышали мастера (мс от старта), для цвета светодиода.
static MASTER_SEEN_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// Молчать до этого момента (мс от старта), команда SILENT; 0 - говорить.
static SILENT_UNTIL_MS: AtomicU32 = AtomicU32::new(0);

/// По своей инициативе ничего не слать: соседа прошивают по шине.
fn silent() -> bool {
    let until = SILENT_UNTIL_MS.load(Ordering::Relaxed);
    until != 0 && (now_ms().wrapping_sub(until) as i32) < 0
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // До любой настройки железа: если перед сбросом пришла команда «в загрузчик» -
    // уходим в ПЗУ, пока такты и периферия в состоянии после сброса.
    boot::enter_if_requested();

    let p = embassy_stm32::init(clocks());
    info!("Volt-Node {}.{}.{}", FW[0], FW[1], FW[2]);
    volt::init(embassy_stm32::flash::Flash::new_blocking(p.FLASH));

    // --- шина: 250 кбит/с арбитраж, 1 Мбит/с данные, BRS - как у ПЗУ-загрузчика
    let mut cfg = can::CanConfigurator::new(p.FDCAN1, p.PD0, p.PD1, Irqs);
    cfg.set_bitrate(250_000);
    cfg.set_fd_data_bitrate(1_000_000, true);
    let (tx, rx, _props) = cfg.into_normal_mode().split();

    // --- RGB, общий анод: светит низкий уровень, отсюда ActiveLow
    let pwm = SimplePwm::new(
        p.TIM3,
        Some(PwmPin::new(p.PA6, OutputType::PushPull)),
        Some(PwmPin::new(p.PA7, OutputType::PushPull)),
        Some(PwmPin::new(p.PB0, OutputType::PushPull)),
        None,
        khz(1),
        CountingMode::EdgeAlignedUp,
    );

    // --- АЦП: PA0 - выход усилителя, PA1 - опора 1.65 В. Такт АЦП - PCLK/2 = 32 МГц
    // (предел G0 - 35 МГц): от него считаются частоты отсчётов окон (FS_FAST/FS_SLOW)
    let mut acfg = AdcConfig::default();
    acfg.clock = Some(Clock::Sync { div: CkModePclk::DIV2 });
    let adc = Adc::new_with_config(p.ADC1, acfg);

    spawner.spawn(can_tx(tx).unwrap());
    spawner.spawn(can_rx(rx).unwrap());
    spawner.spawn(led(pwm.split()).unwrap());
    spawner.spawn(measure(adc, p.PA0.degrade_adc(), p.PA1.degrade_adc(), p.DMA1_CH1).unwrap());

    // приветствие: узел появился на шине, мастеру не надо ждать опроса
    send_info(Id::new(Class::Discover, ME, 0)).await;
}

/// HSE 8 МГц -> PLL: R 64 МГц ядро, Q 32 МГц FDCAN. Шина тактуется от кварца,
/// без него битовое время разъезжается с остальными узлами (docs/BUS.md).
fn clocks() -> embassy_stm32::Config {
    use embassy_stm32::rcc::*;
    let mut c = embassy_stm32::Config::default();
    c.rcc.hse = Some(Hse { freq: Hertz(8_000_000), mode: HseMode::Oscillator });
    c.rcc.pll = Some(Pll {
        source: PllSource::HSE,
        prediv: PllPreDiv::DIV1,
        mul: PllMul::MUL16,
        divp: None,
        divq: Some(PllQDiv::DIV4),
        divr: Some(PllRDiv::DIV2),
    });
    c.rcc.sys = Sysclk::PLL1_R;
    c.rcc.mux.fdcansel = mux::Fdcansel::PLL1_Q;
    c
}

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

async fn send_info(id: Id) {
    let mut o = Out::new(id);
    o.len = node_info().write(&mut o.data).unwrap_or(0);
    TX.send(o).await;
}

fn node_info() -> NodeInfo {
    NodeInfo { proto: fcan::PROTO_VERSION, node: ME, fw: FW, uid: embassy_stm32::uid::uid() }
}

#[embassy_executor::task]
async fn can_tx(mut tx: CanTx<'static>) {
    loop {
        let o = TX.receive().await;
        // FD допускает не любую длину: дополняем нулями до ближайшей разрешённой
        let len = fcan::fd_len(o.len).unwrap_or(64);
        let Some(sid) = embedded_can::StandardId::new(o.id.raw()) else { continue };
        let Ok(frame) = FdFrame::new(Header::new_fd(sid.into(), len as u8, false, true), &o.data[..len]) else {
            continue;
        };
        tx.write_fd(&frame).await;
    }
}

#[embassy_executor::task]
async fn can_rx(mut rx: CanRx<'static>) {
    loop {
        let env = match rx.read_fd().await {
            Ok(e) => e,
            Err(e) => {
                warn!("шина: {}", e);
                continue;
            }
        };
        let frame = env.frame;
        let embedded_can::Id::Standard(sid) = *frame.id() else { continue };
        let Some(id) = Id::from_raw(sid.as_raw()) else { continue };
        let n = (frame.header().len() as usize).min(frame.data().len());
        let data = &frame.data()[..n];

        if fcan::is_boot_request(id, ME, data) {
            info!("в загрузчик");
            let mut o = Out::new(Id::new(Class::Boot, ME, 1));
            o.data[..4].copy_from_slice(&fcan::BOOT_MAGIC);
            o.len = 4;
            TX.send(o).await;
            Timer::after(Duration::from_millis(20)).await; // подтверждение успевает уйти
            boot::request_and_reset();
        }
        if !id.is_for(ME) {
            continue;
        }
        match id.class {
            Class::Discover => send_info(Id::new(Class::Discover, ME, 0)).await,
            // только канал 0: ПЗУ-загрузчик соседа во время прошивки шлёт кадры с
            // идентификаторами 0x00-0x92, и 0x92 - это «узел 2, канал 2» (PROTOCOL.md).
            // Адрес 0 - всем (SILENT); 0x80 среди кодов загрузчика нет.
            Class::Command if id.channel == 0 => {
                MASTER_SEEN_MS.store(now_ms(), Ordering::Relaxed);
                if let Ok(cmd) = Command::read(data) {
                    command(cmd).await;
                }
            }
            _ => {}
        }
    }
}

async fn command(cmd: Command<'_>) {
    let mut buf = [0u8; 61];
    let (status, n) = match cmd.op {
        op::PING => (Status::Ok, 0),
        op::INFO => (Status::Ok, node_info().write(&mut buf).unwrap_or(0)),
        op::LED => match cmd.args {
            [r, g, b, ..] => {
                LED_CMD.signal((*r, *g, *b));
                (Status::Ok, 0)
            }
            _ => (Status::BadArgs, 0),
        },
        op::SILENT => match cmd.args {
            [lo, hi, ..] => {
                let s = u16::from_le_bytes([*lo, *hi]) as u32;
                // 0 в SILENT_UNTIL_MS значит «говорить» - его и обходим
                SILENT_UNTIL_MS.store(if s == 0 { 0 } else { now_ms().wrapping_add(s * 1000) | 1 }, Ordering::Relaxed);
                (Status::Ok, 0)
            }
            _ => (Status::BadArgs, 0),
        },
        op::RESET => {
            reply(cmd, Status::Ok, &[]).await;
            Timer::after(Duration::from_millis(20)).await;
            cortex_m::peripheral::SCB::sys_reset();
        }
        op::VOLT_PERIOD => match cmd.args {
            [lo, hi, ..] => {
                PERIOD_MS.store(u16::from_le_bytes([*lo, *hi]), Ordering::Relaxed);
                (Status::Ok, 0)
            }
            _ => (Status::BadArgs, 0),
        },
        op::VOLT_READ => (Status::Ok, volt::latest().write(&mut buf).unwrap_or(0)),
        op::VOLT_ZERO => {
            buf[0] = volt::set_zero() as u8;
            (Status::Ok, 1)
        }
        op::VOLT_WIRE => (Status::Ok, volt::wire().write(&mut buf).unwrap_or(0)),
        _ => (Status::UnknownOp, 0),
    };
    reply(cmd, status, &buf[..n]).await;
}

async fn reply(cmd: Command<'_>, status: Status, data: &[u8]) {
    let mut o = Out::new(Id::new(Class::Reply, ME, 0));
    let r = Reply { op: cmd.op, seq: cmd.seq, status: status as u8, data };
    o.len = r.write(&mut o.data).unwrap_or(0);
    TX.send(o).await;
}

/// Частоты отсчётов окон: такт АЦП 32 МГц / (выборка + 12.5 тактов преобразования).
const FS_FAST: u32 = 2_285_714; // 1.5 такта
const FS_SLOW: u32 = 184_971; // 160.5 такта
const WINDOW: usize = 8192; // быстрое - 3.6 мс, медленное - 44 мс
/// Распознавание провода - раз в столько тиков по 20 мс.
const WIRE_EVERY: u32 = 25;

type Ch = AnyAdcChannel<'static, ADC1>;

/// Измерение: каждые 20 мс усреднённый отсчёт; с заданным периодом - на шину.
/// Раз в 0.5 с - два окна осциллограммы через DMA и распознавание провода.
#[embassy_executor::task]
async fn measure(mut adc: Adc<'static, ADC1>, mut out: Ch, mut vref: Ch, mut dma: Peri<'static, DMA1_CH1>) {
    let mut vrefint = adc.enable_vrefint();
    let mut ticker = Ticker::every(Duration::from_millis(20));
    let mut last_sent = Instant::now();
    let mut seq: u8 = 0;
    let mut tick: u32 = 0;
    // буферы живут в статической памяти задачи, не на стеке
    let mut buf = [0u16; WINDOW];
    let mut edges = [0u32; wire::MAX_EDGES];
    let mut holder = wire::Holder::default();
    let mut last_kind = WireKind::Unknown;
    loop {
        ticker.next().await;
        const N: u32 = 64;
        let (mut s_out, mut s_ref) = (0u32, 0u32);
        for _ in 0..N {
            s_out += adc.blocking_read(&mut out, SampleTime::CYCLES79_5) as u32;
            s_ref += adc.blocking_read(&mut vref, SampleTime::CYCLES79_5) as u32;
        }
        let vint = adc.blocking_read(&mut vrefint, SampleTime::CYCLES160_5);
        let s = volt::update(seq, s_out, s_ref, N, vint);
        seq = seq.wrapping_add(1);
        let period = PERIOD_MS.load(Ordering::Relaxed);

        if period != 0 && !silent() && last_sent.elapsed() >= Duration::from_millis(period as u64) {
            last_sent = Instant::now();
            let mut o = Out::new(Id::new(Class::Measure, ME, fcan::volt_ch::DC));
            o.len = s.write(&mut o.data).unwrap_or(0);
            // очередь полна - шина стоит; измерение не ждёт её, пропускаем
            let _ = TX.try_send(o);
        }

        tick += 1;
        if tick % WIRE_EVERY != 0 {
            continue;
        }
        let scale = volt::Scale::new(s_ref, N, vint);
        adc.read(dma.reborrow(), Irqs, [(&mut out, SampleTime::CYCLES1_5)].into_iter(), &mut buf).await;
        let fast = wire::classify(&buf, |r| scale.mv(r), FS_FAST, &mut edges);
        adc.read(dma.reborrow(), Irqs, [(&mut out, SampleTime::CYCLES160_5)].into_iter(), &mut buf).await;
        let slow = wire::classify(&buf, |r| scale.mv(r), FS_SLOW, &mut edges);
        let mut w = holder.update(wire::pick(fast, slow), now_ms());
        if s.flags & volt_flag::OVER != 0 {
            w.flags |= wire_flag::OVER;
        }
        volt::set_wire(w);
        if w.kind != last_kind {
            last_kind = w.kind;
            info!("провод: {} {} мВ {}", w.kind, w.mean_mv, w.rate);
            if period != 0 && !silent() {
                let mut o = Out::new(Id::new(Class::Measure, ME, fcan::volt_ch::WIRE));
                o.len = w.write(&mut o.data).unwrap_or(0);
                let _ = TX.try_send(o);
            }
        }
    }
}

/// Светодиод: зелёный медленно мигает - мастер на связи; жёлтый - мастера не
/// слышно дольше 3 с; цвет от мастера - пока он его не снимет (0, 0, 0).
#[embassy_executor::task]
async fn led(ch: SimplePwmChannels<'static, TIM3>) {
    let SimplePwmChannels { ch1: mut r, ch2: mut g, ch3: mut b, .. } = ch;
    for c in [&mut r, &mut g, &mut b] {
        c.set_polarity(OutputPolarity::ActiveLow);
        c.enable();
    }
    let mut forced: Option<(u8, u8, u8)> = None;
    let mut phase = false;
    loop {
        if let Some(c) = LED_CMD.try_take() {
            forced = (c != (0, 0, 0)).then_some(c);
        }
        let seen = MASTER_SEEN_MS.load(Ordering::Relaxed);
        let online = seen != u32::MAX && now_ms().wrapping_sub(seen) < 3000;
        let (cr, cg, cb) = match forced {
            Some(c) => c,
            None if online => (0, if phase { 40 } else { 4 }, 0),
            None => (if phase { 60 } else { 0 }, if phase { 30 } else { 0 }, 0),
        };
        // красный стоит через 1 кОм, зелёный и синий через 220 Ом: яркость разная,
        // мастер задаёт цвет как есть
        r.set_duty_cycle_fraction(cr as u32, 255);
        g.set_duty_cycle_fraction(cg as u32, 255);
        b.set_duty_cycle_fraction(cb as u32, 255);
        phase = !phase;
        Timer::after(Duration::from_millis(500)).await;
    }
}
