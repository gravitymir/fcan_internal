//! Что за провод под щупом - по осциллограмме.
//!
//! Узел снимает два окна через DMA: быстрое (2.29 Msps, 3.6 мс - для CAN) и
//! медленное (185 ksps, 44 мс - для LIN, K-line, ШИМ). Каждое разбирается здесь,
//! без железа: на вход - отсчёты АЦП и их пересчёт в милливольты, на выход -
//! `WireReport` (lib/fw/fcan). Тесты - на синтетических сигналах, `cargo test`.
//!
//! Порядок разбора окна:
//! 1. размах мал - постоянное (или ноль);
//! 2. два уровня с гистерезисом 35/65 % размаха; много отсчётов между ними -
//!    переменное без уровней (синус, пила);
//! 3. второй уровень почти не встречается - постоянное с выбросами;
//! 4. фронты строго периодичны - ШИМ (частота и заполнение);
//! 5. длительности кратны одному биту - данные: по уровням и скорости это
//!    CAN (покой 2.5 В), LIN (есть break) или K-line (10.4 кбит/с).
#![cfg_attr(not(test), no_std)]

pub mod scope;

use fcan::{WireKind, WireReport, wire_flag};

/// Сколько фронтов окна разбирается; остальные только считаются.
pub const MAX_EDGES: usize = 1024;

const RISE: u32 = 1;

/// Разобрать окно. `to_mv` - отсчёт АЦП в милливольты на щупах, `fs` - частота
/// отсчётов, `edges` - рабочий буфер под фронты (длина - сколько разбирать).
pub fn classify<F: Fn(u16) -> i32>(raw: &[u16], to_mv: F, fs: u32, edges: &mut [u32]) -> WireReport {
    let n = raw.len().max(1);
    let (mut lo, mut hi, mut sum) = (i32::MAX, i32::MIN, 0i64);
    for &r in raw {
        let v = to_mv(r);
        lo = lo.min(v);
        hi = hi.max(v);
        sum += v as i64;
    }
    let mean = (sum / n as i64) as i32;
    let mut rep = WireReport { kind: WireKind::Unknown, flags: 0, mean_mv: mean, low_mv: lo, high_mv: hi, rate: 0, duty: 0 };
    if raw.is_empty() {
        return rep;
    }

    // 1. постоянное: размах в пределах шума (АЦП - около 21 мВ на щупах на отсчёт)
    let swing = hi - lo;
    if swing < 300.max(mean.abs() / 20) {
        rep.kind = dc_kind(mean);
        return rep;
    }

    // 2. два уровня с гистерезисом
    let th_lo = lo + swing * 35 / 100;
    let th_hi = lo + swing * 65 / 100;
    let (mut sl, mut nl, mut sh, mut nh, mut mid) = (0i64, 0usize, 0i64, 0usize, 0usize);
    let mut state: Option<bool> = None;
    let (mut ne, mut m) = (0usize, 0usize);
    for (i, &r) in raw.iter().enumerate() {
        let v = to_mv(r);
        let now = if v <= th_lo {
            sl += v as i64;
            nl += 1;
            Some(false)
        } else if v >= th_hi {
            sh += v as i64;
            nh += 1;
            Some(true)
        } else {
            mid += 1;
            None
        };
        if let (Some(was), Some(is)) = (state, now) {
            if was != is {
                if m < edges.len() {
                    edges[m] = ((i as u32) << 1) | is as u32;
                    m += 1;
                }
                ne += 1;
            }
        }
        if now.is_some() {
            state = now;
        }
    }
    let _ = ne;
    let edges = &edges[..m];
    if nl == 0 || nh == 0 {
        return rep;
    }
    let low = (sl / nl as i64) as i32;
    let high = (sh / nh as i64) as i32;
    rep.low_mv = low;
    rep.high_mv = high;
    rep.duty = (nh * 1000 / (nl + nh)) as u16;

    if mid * 100 > n * 10 {
        rep.kind = WireKind::Ac;
        rep.rate = freq_mhz(edges, fs);
        return rep;
    }

    // 3. постоянное с короткими выбросами
    if nl.min(nh) * 100 < n {
        let base = if nl > nh { low } else { high };
        rep.kind = dc_kind(base);
        rep.mean_mv = base;
        rep.flags |= wire_flag::NOISY;
        return rep;
    }
    if edges.len() < 3 {
        return rep;
    }

    // 4. ШИМ: период от подъёма до подъёма и время наверху - постоянны
    if let Some((period, high_t, count)) = periodic(edges) {
        rep.kind = WireKind::Pwm;
        rep.rate = (fs as u64 * 1000 * count as u64 / period) as u32;
        rep.duty = (high_t * 1000 / period) as u16;
        return rep;
    }

    // 5. данные
    let Some((bitrate, longest_low)) = serial(edges, fs) else {
        return rep;
    };
    rep.rate = bitrate;
    rep.kind = WireKind::Serial;
    let recessive_low = nl > nh;
    let recessive = if recessive_low { low } else { high };
    let in_can = |v: i32| (1000..=4500).contains(&v);
    if in_can(low) && in_can(high) && (500..=2500).contains(&(high - low)) && (2000..=3000).contains(&recessive) {
        rep.kind = if recessive_low { WireKind::CanH } else { WireKind::CanL };
        rep.rate = snap(bitrate, &[125_000, 250_000, 500_000, 1_000_000]).unwrap_or(bitrate);
    } else if high >= 6000 && low < 3000 {
        let std = snap(bitrate, &[2400, 4800, 9600, 10_400, 19_200, 20_000]);
        if longest_low >= 11 {
            // break: 13 бит и больше на нуле; в байте данных нулей подряд не больше 9
            rep.kind = WireKind::Lin;
            rep.rate = std.unwrap_or(bitrate);
        } else if std == Some(10_400) {
            rep.kind = WireKind::KLine;
            rep.rate = 10_400;
        }
    }
    rep
}

fn dc_kind(mv: i32) -> WireKind {
    if mv.abs() < 500 { WireKind::Zero } else { WireKind::Dc }
}

fn pos(e: u32) -> u64 {
    (e >> 1) as u64
}

/// Частота по подъёмам: (подъёмов - 1) периодов между первым и последним, мГц.
fn freq_mhz(edges: &[u32], fs: u32) -> u32 {
    let mut rises = edges.iter().filter(|&&e| e & RISE != 0);
    let Some(&first) = rises.next() else { return 0 };
    let (mut last, mut k) = (first, 0u64);
    for &e in rises {
        last = e;
        k += 1;
    }
    if k == 0 {
        return 0;
    }
    (fs as u64 * 1000 * k / (pos(last) - pos(first))) as u32
}

/// Периодичность: (сумма периодов, сумма времени наверху, число периодов).
fn periodic(edges: &[u32]) -> Option<(u64, u64, usize)> {
    let first = edges.iter().position(|&e| e & RISE != 0)?;
    let e = &edges[first..];
    // после первого подъёма фронты должны чередоваться: спад, подъём, спад...
    let periods = (e.len() - 1) / 2;
    if periods < 2 {
        return None;
    }
    let (mut psum, mut hsum) = (0u64, 0u64);
    for k in 0..periods {
        psum += pos(e[2 * k + 2]) - pos(e[2 * k]);
        hsum += pos(e[2 * k + 1]) - pos(e[2 * k]);
    }
    let (pm, hm) = (psum / periods as u64, hsum / periods as u64);
    let tol = |mean: u64| 2.max(mean / 20);
    for k in 0..periods {
        let p = pos(e[2 * k + 2]) - pos(e[2 * k]);
        let h = pos(e[2 * k + 1]) - pos(e[2 * k]);
        if p.abs_diff(pm) > tol(pm) || h.abs_diff(hm) > tol(pm) {
            return None;
        }
    }
    Some((psum, hsum, periods))
}

/// Данные: все промежутки между фронтами кратны одному биту.
/// Возвращает (бит/с, самый длинный ноль в битах).
fn serial(edges: &[u32], fs: u32) -> Option<(u32, u32)> {
    let d = |j: usize| pos(edges[j + 1]) - pos(edges[j]);
    let k = edges.len() - 1;
    let dmin = (0..k).map(d).min()?.max(1);
    // бит - среднее коротких промежутков (до 1.5 самого короткого), в 1/256 отсчёта
    let (mut s, mut c) = (0u64, 0u64);
    for j in 0..k {
        if d(j) * 2 <= dmin * 3 {
            s += d(j);
            c += 1;
        }
    }
    let unit = s * 256 / c;
    let (mut fit, mut bits, mut total, mut longest_low) = (0usize, 0u64, 0u64, 0u32);
    for j in 0..k {
        let x = d(j) * 256;
        let nb = ((x + unit / 2) / unit).max(1);
        if x.abs_diff(nb * unit) <= 256.max(unit * 3 / 10) {
            fit += 1;
            bits += nb;
            total += d(j);
            // после спада идёт нижний уровень
            if edges[j] & RISE == 0 {
                longest_low = longest_low.max(nb as u32);
            }
        }
    }
    if fit * 100 < k * 80 || total == 0 {
        return None;
    }
    Some(((fs as u64 * bits / total) as u32, longest_low))
}

/// Ближайшая стандартная скорость в пределах 8 %.
fn snap(rate: u32, table: &[u32]) -> Option<u32> {
    table.iter().copied().find(|&t| rate.abs_diff(t) as u64 * 100 <= t as u64 * 8)
}

/// Из двух окон: CAN и быстрые данные видно только в быстром, остальное - в медленном.
pub fn pick(fast: WireReport, slow: WireReport) -> WireReport {
    match fast.kind {
        WireKind::CanH | WireKind::CanL => fast,
        WireKind::Serial if fast.rate > 50_000 => fast,
        _ => slow,
    }
}

/// K-line и LIN молчат между посылками, CAN - между кадрами: в окно попадает
/// только покой, и это выглядит как постоянное. Пока покой на том же уровне,
/// что и у недавно виденных данных, - отдаём данные с флагом HELD.
#[derive(Default)]
pub struct Holder {
    last: Option<(WireReport, u32)>,
}

impl Holder {
    pub const HOLD_MS: u32 = 3000;

    pub fn update(&mut self, r: WireReport, now_ms: u32) -> WireReport {
        use WireKind::*;
        match r.kind {
            CanH | CanL | Lin | KLine | Serial => {
                self.last = Some((r, now_ms));
                r
            }
            Dc | Zero => match self.last {
                Some((held, t)) if now_ms.wrapping_sub(t) < Self::HOLD_MS && r.mean_mv.abs_diff(idle(&held)) < 1000 => {
                    WireReport { flags: held.flags | wire_flag::HELD, ..held }
                }
                _ => {
                    self.last = None;
                    r
                }
            },
            _ => {
                self.last = None;
                r
            }
        }
    }
}

/// Уровень покоя линии: у CANH и у K-line/LIN тот, где линия проводит больше времени.
fn idle(r: &WireReport) -> i32 {
    match r.kind {
        WireKind::CanH => r.low_mv,
        _ => r.high_mv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: u32 = 2_285_714; // 32 МГц / (1.5 + 12.5)
    const SLOW: u32 = 184_971; // 32 МГц / (160.5 + 12.5)
    const N: usize = 8192;
    const LSB: i32 = 21; // мВ на щупах на отсчёт, как у платы

    fn raw(mv: i32) -> u16 {
        ((mv + 43_000) / LSB).clamp(0, 4095) as u16
    }
    fn to_mv(r: u16) -> i32 {
        r as i32 * LSB - 43_000
    }

    /// Повторяемый шум ±amp мВ.
    struct Noise(u32);
    impl Noise {
        fn next(&mut self, amp: i32) -> i32 {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((self.0 >> 16) as i32 % (2 * amp + 1)) - amp
        }
    }

    fn run(f: impl Fn(f64) -> i32, fs: u32) -> WireReport {
        let mut nz = Noise(1);
        let v: Vec<u16> = (0..N).map(|i| raw(f(i as f64 / fs as f64) + nz.next(40))).collect();
        let mut e = [0u32; MAX_EDGES];
        classify(&v, to_mv, fs, &mut e)
    }

    /// Последовательная линия: биты по времени, `idle` - уровень покоя.
    fn bits_signal(bits: &[bool], rate: f64, one: i32, zero: i32) -> impl Fn(f64) -> i32 + '_ {
        move |t| {
            let k = (t * rate) as usize;
            if bits.get(k).copied().unwrap_or(true) { one } else { zero }
        }
    }

    /// Байт UART: старт 0, 8 бит младшим вперёд, стоп 1.
    fn uart(out: &mut Vec<bool>, b: u8) {
        out.push(false);
        for i in 0..8 {
            out.push(b >> i & 1 != 0);
        }
        out.push(true);
    }

    fn within(v: u32, want: u32, pct: u32) -> bool {
        v.abs_diff(want) * 100 <= want * pct
    }

    #[test]
    fn dc_and_zero() {
        let r = run(|_| 12_400, SLOW);
        assert_eq!(r.kind, WireKind::Dc);
        assert!(r.mean_mv.abs_diff(12_400) < 60, "{r:?}");
        assert_eq!(run(|_| 0, SLOW).kind, WireKind::Zero);
        assert_eq!(run(|_| -5_000, SLOW).kind, WireKind::Dc);
    }

    #[test]
    fn dc_with_spikes() {
        let r = run(|t| if (t * 1000.0) as u32 % 10 == 0 && (t * 1e5) as u32 % 100 < 2 { 20_000 } else { 13_800 }, SLOW);
        assert_eq!(r.kind, WireKind::Dc, "{r:?}");
        assert!(r.flags & wire_flag::NOISY != 0);
        assert!(r.mean_mv.abs_diff(13_800) < 100);
    }

    #[test]
    fn pwm_injector() {
        // 150 Гц, 32 %, 0 / 12 В
        let r = run(|t| if (t * 150.0).fract() < 0.32 { 12_000 } else { 0 }, SLOW);
        assert_eq!(r.kind, WireKind::Pwm, "{r:?}");
        assert!(within(r.rate, 150_000, 2), "{r:?}");
        assert!(r.duty.abs_diff(320) <= 10, "{r:?}");
    }

    #[test]
    fn pwm_fast() {
        // топливный насос: 20 кГц, 75 %
        let r = run(|t| if (t * 20_000.0).fract() < 0.75 { 12_000 } else { 0 }, SLOW);
        assert_eq!(r.kind, WireKind::Pwm, "{r:?}");
        assert!(within(r.rate, 20_000_000, 3), "{r:?}");
        assert!(r.duty.abs_diff(750) <= 40, "{r:?}");
    }

    fn lin_frames(rate: f64) -> Vec<bool> {
        let mut b = Vec::new();
        while (b.len() as f64) < 0.05 * rate {
            b.extend([true; 20]); // покой между кадрами
            b.extend([false; 13]); // break
            b.push(true); // разделитель
            uart(&mut b, 0x55); // sync
            for x in [0x3c, 0x12, 0x00, 0xff, 0xa5, 0x7e] {
                uart(&mut b, x);
            }
        }
        b
    }

    #[test]
    fn lin_19200() {
        let bits = lin_frames(19_200.0);
        let r = run(bits_signal(&bits, 19_200.0, 12_000, 600), SLOW);
        assert_eq!(r.kind, WireKind::Lin, "{r:?}");
        assert_eq!(r.rate, 19_200);
    }

    #[test]
    fn kline_10400() {
        let mut bits = vec![true; 30];
        for x in [0x81, 0x10, 0xf1, 0x81, 0x03, 0xc1, 0x57, 0x8f, 0xef, 0x00, 0x33, 0xc3] {
            uart(&mut bits, x);
            bits.extend([true; 3]); // межбайтовая пауза
        }
        let r = run(bits_signal(&bits, 10_400.0, 12_000, 800), SLOW);
        assert_eq!(r.kind, WireKind::KLine, "{r:?}");
        assert_eq!(r.rate, 10_400);
    }

    /// Биты CAN: случайные, но не больше 5 одинаковых подряд (вставка бита).
    fn can_bits() -> Vec<bool> {
        let mut nz = Noise(7);
        let mut b = vec![true; 11];
        let mut run_len = 0;
        while b.len() < 2000 {
            if b.len() % 130 == 0 {
                b.extend([true; 11]); // межкадровый промежуток
                continue;
            }
            let mut x = nz.next(1) >= 0;
            if run_len >= 5 && b.last() == Some(&x) {
                x = !x;
            }
            run_len = if b.last() == Some(&x) { run_len + 1 } else { 1 };
            b.push(x);
        }
        b
    }

    #[test]
    fn can_h_500k() {
        let bits = can_bits();
        // CANH: покой (1) - 2.5 В, доминант (0) - 3.5 В
        let r = run(bits_signal(&bits, 500_000.0, 2_500, 3_500), FAST);
        assert_eq!(r.kind, WireKind::CanH, "{r:?}");
        assert_eq!(r.rate, 500_000);
    }

    #[test]
    fn can_l_250k() {
        let bits = can_bits();
        let r = run(bits_signal(&bits, 250_000.0, 2_500, 1_500), FAST);
        assert_eq!(r.kind, WireKind::CanL, "{r:?}");
        assert_eq!(r.rate, 250_000);
    }

    #[test]
    fn can_other_rates() {
        let bits = can_bits();
        for rate in [125_000u32, 1_000_000] {
            let r = run(bits_signal(&bits, rate as f64, 2_500, 3_500), FAST);
            eprintln!("CAN {rate}: {r:?}");
            assert_eq!((r.kind, r.rate), (WireKind::CanH, rate), "{r:?}");
        }
    }

    #[test]
    fn lin_9600() {
        let bits = lin_frames(9_600.0);
        let r = run(bits_signal(&bits, 9_600.0, 12_000, 600), SLOW);
        assert_eq!((r.kind, r.rate), (WireKind::Lin, 9_600), "{r:?}");
    }

    #[test]
    fn irregular_is_not_data() {
        // переключения через случайные промежутки 7-300 отсчётов: не ШИМ и не данные
        let mut nz = Noise(3);
        let mut v = Vec::new();
        let mut hi = false;
        while v.len() < N {
            let len = 7 + nz.next(146).unsigned_abs() as usize * 2;
            v.extend(std::iter::repeat(raw(if hi { 9_000 } else { 0 })).take(len));
            hi = !hi;
        }
        v.truncate(N);
        let mut e = [0u32; MAX_EDGES];
        let r = classify(&v, to_mv, SLOW, &mut e);
        eprintln!("irregular: {r:?}");
        assert_eq!(r.kind, WireKind::Unknown, "{r:?}");
    }

    #[test]
    fn sine_is_ac() {
        let r = run(|t| (10_000.0 * (t * 2.0 * core::f64::consts::PI * 400.0).sin()) as i32, SLOW);
        assert_eq!(r.kind, WireKind::Ac, "{r:?}");
        assert!(within(r.rate, 400_000, 3), "{r:?}");
    }

    #[test]
    fn pick_window() {
        let can = run(bits_signal(&can_bits(), 500_000.0, 2_500, 3_500), FAST);
        let slow_view = run(|_| 2_700, SLOW);
        assert_eq!(pick(can, slow_view).kind, WireKind::CanH);
        let pwm = run(|t| if (t * 150.0).fract() < 0.5 { 12_000 } else { 0 }, SLOW);
        let fast_view = run(|_| 12_000, FAST);
        assert_eq!(pick(fast_view, pwm).kind, WireKind::Pwm);
    }

    #[test]
    fn holder_keeps_quiet_kline() {
        let mut h = Holder::default();
        let k = WireReport { kind: WireKind::KLine, flags: 0, mean_mv: 11_000, low_mv: 800, high_mv: 12_000, rate: 10_400, duty: 900 };
        let idle = WireReport { kind: WireKind::Dc, flags: 0, mean_mv: 12_050, low_mv: 12_000, high_mv: 12_100, rate: 0, duty: 0 };
        assert_eq!(h.update(k, 0), k);
        let r = h.update(idle, 1000);
        assert_eq!(r.kind, WireKind::KLine);
        assert!(r.flags & wire_flag::HELD != 0);
        // долго молчит - это уже постоянное
        assert_eq!(h.update(idle, 5000).kind, WireKind::Dc);
        // щуп переставили на массу - сразу ноль
        h.update(k, 6000);
        let zero = WireReport { kind: WireKind::Zero, mean_mv: 0, ..idle };
        assert_eq!(h.update(zero, 6500).kind, WireKind::Zero);
    }
}
