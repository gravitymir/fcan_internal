//! Осциллограмма по запросу (`VOLT_SCOPE`): из окна АЦП - точки для мастера.
//!
//! Окно то же, что и у распознавания: 8192 отсчёта. Мастер просит шаг
//! прореживания и число точек; узел ищет в окне фронт вверх через середину
//! размаха и ставит его на четверть снимка - повторяющийся сигнал от снимка к
//! снимку стоит на месте, как у осциллографа с синхронизацией.

use fcan::scope_units;

/// Меньше этого размаха (мВ) синхронизироваться не по чему - шум.
const MIN_SWING: i32 = 300;

/// Снимок из `span` отсчётов окна: с какого отсчёта начать и где в нём фронт.
/// `None` - фронта нет (постоянное, шум) или он не помещается так, чтобы до
/// него была четверть снимка, а после - остальное; тогда снимок - с начала окна.
pub fn trigger<F: Fn(u16) -> i32>(raw: &[u16], to_mv: F, span: usize) -> Option<(usize, usize)> {
    if span == 0 || span > raw.len() {
        return None;
    }
    let (mut lo, mut hi) = (i32::MAX, i32::MIN);
    for &r in raw {
        let v = to_mv(r);
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let swing = hi - lo;
    if swing < MIN_SWING {
        return None;
    }
    // гистерезис 40/60 %: дребезг на фронте не даёт ложного срабатывания
    let th_lo = lo + swing * 40 / 100;
    let th_hi = lo + swing * 60 / 100;
    let pre = span / 4;
    let last = raw.len() - (span - pre);
    let mut armed = false;
    for (i, &r) in raw.iter().enumerate().take(last + 1) {
        let v = to_mv(r);
        if v <= th_lo {
            armed = true;
        } else if armed && v >= th_hi {
            if i >= pre {
                return Some((i - pre, pre));
            }
            armed = false;
        }
    }
    None
}

/// `count` точек с отсчёта `start`, по `step` отсчётов на точку (среднее), в
/// единицах осциллограммы (`fcan::SCOPE_UNIT_MV`). Отсчётов должно хватить:
/// `start + count * step <= raw.len()`.
pub fn points<'a, F: Fn(u16) -> i32 + 'a>(
    raw: &'a [u16],
    to_mv: F,
    start: usize,
    step: usize,
    count: usize,
) -> impl Iterator<Item = i16> + 'a {
    let step = step.max(1);
    raw[start..start + count * step].chunks_exact(step).map(move |c| {
        let sum: u32 = c.iter().map(|&r| r as u32).sum();
        let avg = (sum + step as u32 / 2) / step as u32;
        scope_units(to_mv(avg as u16))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSB: i32 = 21;

    fn raw(mv: i32) -> u16 {
        ((mv + 43_000) / LSB).clamp(0, 4095) as u16
    }
    fn to_mv(r: u16) -> i32 {
        r as i32 * LSB - 43_000
    }

    /// Меандр 0/12 В, период `p`, сдвиг фазы `ph`.
    fn square(n: usize, p: usize, ph: usize) -> Vec<u16> {
        (0..n).map(|i| raw(if (i + ph) % p < p / 2 { 0 } else { 12_000 })).collect()
    }

    #[test]
    fn edge_lands_on_quarter() {
        for ph in [0, 137, 400, 999] {
            let w = square(8192, 1000, ph);
            let (start, trig) = trigger(&w, to_mv, 2048).unwrap();
            assert_eq!(trig, 512);
            let e = start + trig;
            assert!(to_mv(w[e - 1]) < 1000 && to_mv(w[e]) > 11_000, "ph {ph}: фронт не на месте");
            assert!(start + 2048 <= w.len());
        }
    }

    #[test]
    fn same_picture_every_shot() {
        // разная фаза окна - одинаковый снимок
        let a: Vec<i16> = {
            let w = square(8192, 700, 13);
            let (s, _) = trigger(&w, to_mv, 4096).unwrap();
            points(&w, to_mv, s, 1, 4096).collect()
        };
        let b: Vec<i16> = {
            let w = square(8192, 700, 500);
            let (s, _) = trigger(&w, to_mv, 4096).unwrap();
            points(&w, to_mv, s, 1, 4096).collect()
        };
        assert_eq!(a, b);
    }

    #[test]
    fn no_edge() {
        let dc = vec![raw(12_000); 8192];
        assert_eq!(trigger(&dc, to_mv, 1024), None);
        // единственный фронт слишком поздно: после него не поместится снимок
        let mut late = vec![raw(0); 8192];
        late[8000..].fill(raw(5000));
        assert_eq!(trigger(&late, to_mv, 1024), None);
        // снимок длиннее окна
        assert_eq!(trigger(&square(100, 10, 0), to_mv, 101), None);
    }

    #[test]
    fn decimation_averages() {
        let w: Vec<u16> = (0..8192u32).map(|i| raw(if i % 2 == 0 { 0 } else { 2100 })).collect();
        let p: Vec<i16> = points(&w, to_mv, 0, 2, 4096).collect();
        assert_eq!(p.len(), 4096);
        // среднее 0 и 2100 мВ = 1050 мВ, с точностью до отсчёта АЦП
        assert!(p.iter().all(|&v| (v as i32 * 10 - 1050).abs() <= LSB), "{}", p[0]);
        let one: Vec<i16> = points(&w, to_mv, 1, 1, 3).collect();
        assert_eq!(one.len(), 3);
        assert!((one[0] as i32 * 10 - 2100).abs() <= LSB);
    }
}
