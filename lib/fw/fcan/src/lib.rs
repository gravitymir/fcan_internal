//! Протокол внутренней шины CAN FD, версия 1.
//!
//! Описание - `docs/PROTOCOL.md`, план идентификаторов - `docs/BUS.md`. Крейт
//! общий для всех узлов и для мастера (H723): только раскладка кадров, без
//! железа и без выделения памяти. Проверяется тестами на ПК: `cargo test`.
#![cfg_attr(not(test), no_std)]

/// Версия протокола. Узел сообщает её в ответе на поиск.
pub const PROTO_VERSION: u8 = 1;

/// Класс сообщения - старшие 4 бита идентификатора. Меньше номер - выше приоритет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(u8)]
pub enum Class {
    Alarm = 0,
    Command = 1,
    Reply = 2,
    Measure = 3,
    Boot = 14,
    Discover = 15,
}

impl Class {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Class::Alarm,
            1 => Class::Command,
            2 => Class::Reply,
            3 => Class::Measure,
            14 => Class::Boot,
            15 => Class::Discover,
            _ => return None,
        })
    }
}

/// Адреса узлов (docs/BUS.md, «План идентификаторов»).
pub mod node {
    pub const BROADCAST: u8 = 0;
    pub const MASTER: u8 = 1;
    pub const VOLT: u8 = 2;
    pub const CAN_GW: u8 = 3;
    pub const LIN_GW: u8 = 4;

    /// Адрес, который можно дать узлу командой `ADDR`: не «всем» и не мастер.
    pub fn assignable(a: u8) -> bool {
        (2..16).contains(&a)
    }
}

/// Кадр, который шлёт только узел с адресом `me`: ответ, измерение, ответ на
/// поиск, подтверждение BOOT. Принял такой от другого - на шине два узла с
/// одним адресом (кадры загрузчика сюда не попадают: это классы 0 и 1).
pub fn sent_by(id: Id, me: u8) -> bool {
    id.node == me
        && match id.class {
            Class::Reply | Class::Measure => true,
            Class::Discover => id.node != node::BROADCAST,
            Class::Boot => id.channel == 1,
            _ => false,
        }
}

/// Когда и на каком канале узел отвечает на поиск: по номеру кристалла. Два
/// одинаковых узла на одном адресе так почти всегда расходятся - разные
/// идентификаторы делят шину арбитражем, одинаковые - разным временем. Иначе
/// их ответы с одним идентификатором и разными данными сталкивались бы.
/// Возвращает канал и задержку, мс.
pub fn discover_slot(uid: &[u8; 12]) -> (u8, u32) {
    // FNV-1a
    let mut h: u32 = 0x811c_9dc5;
    for &b in uid {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    ((h & 7) as u8, (h >> 3) % 32 * 3)
}

/// Стандартный 11-битный идентификатор: класс (4 бита) | узел (4) | канал (3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Id {
    pub class: Class,
    pub node: u8,
    pub channel: u8,
}

impl Id {
    pub const fn new(class: Class, node: u8, channel: u8) -> Self {
        Id { class, node, channel }
    }

    pub const fn raw(self) -> u16 {
        ((self.class as u16) << 7) | (((self.node & 0x0f) as u16) << 3) | (self.channel & 0x07) as u16
    }

    /// `None` - идентификатор вне стандарта (неизвестный класс или больше 11 бит).
    pub fn from_raw(raw: u16) -> Option<Self> {
        if raw > 0x7ff {
            return None;
        }
        Some(Id {
            class: Class::from_u8((raw >> 7) as u8)?,
            node: ((raw >> 3) & 0x0f) as u8,
            channel: (raw & 0x07) as u8,
        })
    }

    /// Кадр адресован этому узлу: ему лично или всем.
    pub fn is_for(self, me: u8) -> bool {
        self.node == me || self.node == node::BROADCAST
    }
}

/// Длины полезной нагрузки CAN FD. Кадр короче - дополняется нулями до ближайшей.
pub const FD_LENGTHS: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

/// Ближайшая допустимая длина кадра FD, не меньше `n` (`None`, если n > 64).
pub fn fd_len(n: usize) -> Option<usize> {
    FD_LENGTHS.iter().copied().find(|&l| l >= n)
}

/// Ошибка разбора кадра.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// Кадр короче, чем нужно этому сообщению.
    Short,
    /// Буфер для записи мал.
    NoRoom,
}

// ------------------------------------------------------------------ поиск узлов

/// Ответ на поиск (класс 15, свой адрес, канал - `discover_slot`). Запрос -
/// пустой кадр класса 15 на адрес 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct NodeInfo {
    pub proto: u8,
    /// Адрес на шине - сейчас.
    pub node: u8,
    /// Версия прошивки: старшая, младшая, исправление.
    pub fw: [u8; 3],
    /// Уникальный номер кристалла STM32 (96 бит).
    pub uid: [u8; 12],
    /// Что за узел: адрес по умолчанию для этого вида (`node::VOLT`, ...).
    /// Адрес можно сменить командой `ADDR`, вид - нет.
    pub kind: u8,
    /// Флаги `node_flag::*`.
    pub flags: u8,
}

pub mod node_flag {
    /// Узел слышал чужие кадры со своим адресом: на шине двойник.
    pub const ADDR_CONFLICT: u8 = 0x01;
}

impl NodeInfo {
    pub const LEN: usize = 19;

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let b = buf.get_mut(..Self::LEN).ok_or(Error::NoRoom)?;
        b[0] = self.proto;
        b[1] = self.node;
        b[2..5].copy_from_slice(&self.fw);
        b[5..17].copy_from_slice(&self.uid);
        b[17] = self.kind;
        b[18] = self.flags;
        Ok(Self::LEN)
    }

    pub fn read(buf: &[u8]) -> Result<Self, Error> {
        let b = buf.get(..Self::LEN).ok_or(Error::Short)?;
        let mut fw = [0; 3];
        let mut uid = [0; 12];
        fw.copy_from_slice(&b[2..5]);
        uid.copy_from_slice(&b[5..17]);
        Ok(NodeInfo { proto: b[0], node: b[1], fw, uid, kind: b[17], flags: b[18] })
    }
}

// ------------------------------------------------------------------ команды

/// Коды команд. 0x00-0x3f - общие для всех узлов, 0x40-0xff - свои у каждого узла.
pub mod op {
    pub const PING: u8 = 0x01;
    /// Ответ - тот же `NodeInfo`, что и на поиск.
    pub const INFO: u8 = 0x02;
    /// Аргументы: r, g, b (0-255). Все три 0 - светодиод снова у прошивки.
    pub const LED: u8 = 0x03;
    pub const RESET: u8 = 0x04;
    /// Замолчать: ничего не слать по своей инициативе (измерения), на команды
    /// отвечать. Аргумент: на сколько, с, u16 LE (0 - снова говорить). Мастер
    /// шлёт её всем (адрес 0) на время прошивки узла по шине: ПЗУ-загрузчик
    /// принял бы чужой кадр за команду. Срок - на случай, если мастер не вернётся.
    pub const SILENT: u8 = 0x05;
    /// Сменить адрес узлу с этим номером кристалла. Шлётся всем (адрес 0):
    /// у двух одинаковых узлов адрес общий. Аргументы: uid (12 байт), новый
    /// адрес (`node::assignable`). Остальные узлы молчат. Ответ - уже с нового
    /// адреса, байт: 1 - записан во флеш, 0 - только до сброса; следом узел
    /// объявляется на новом адресе, как после включения.
    pub const ADDR: u8 = 0x06;

    // вольтметр
    /// Аргумент: период измерений, мс, u16 LE. 0 - не слать.
    pub const VOLT_PERIOD: u8 = 0x40;
    /// Одно измерение: ответ - `VoltSample`.
    pub const VOLT_READ: u8 = 0x41;
    /// Принять текущее показание за ноль (щупы замкнуты). Ответ - байт: 1 - ноль
    /// записан во флеш и переживёт сброс, 0 - только в ОЗУ.
    pub const VOLT_ZERO: u8 = 0x42;
    /// Что за провод под щупом: ответ - `WireReport`.
    pub const VOLT_WIRE: u8 = 0x43;
    /// Осциллограмма. Аргументы: окно (0 - быстрое 2.29 Msps, 1 - медленное
    /// 185 ksps), шаг прореживания `u16` (1 - каждый отсчёт; иначе среднее по
    /// шагу), число точек `u16` (до 8192 / шаг). Ответ - байт: номер снимка.
    /// Сам снимок - измерениями: `ScopeHead` на канале 2, затем `ScopeChunk`
    /// на канале 3. `Busy` - предыдущий ещё не ушёл.
    pub const VOLT_SCOPE: u8 = 0x44;
}

/// Итог команды - третий байт ответа.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    UnknownOp = 1,
    BadArgs = 2,
    Busy = 3,
}

/// Команда узлу (класс 1, адрес узла, канал 0): код, номер запроса, аргументы.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command<'a> {
    pub op: u8,
    /// Номер запроса - узел возвращает его в ответе, мастер сводит пары.
    pub seq: u8,
    pub args: &'a [u8],
}

impl<'a> Command<'a> {
    pub fn read(buf: &'a [u8]) -> Result<Self, Error> {
        match buf {
            [op, seq, args @ ..] => Ok(Command { op: *op, seq: *seq, args }),
            _ => Err(Error::Short),
        }
    }

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let n = 2 + self.args.len();
        let b = buf.get_mut(..n).ok_or(Error::NoRoom)?;
        b[0] = self.op;
        b[1] = self.seq;
        b[2..].copy_from_slice(self.args);
        Ok(n)
    }
}

/// Ответ узла (класс 2, свой адрес, канал 0): код и номер команды, итог, данные.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply<'a> {
    pub op: u8,
    pub seq: u8,
    pub status: u8,
    pub data: &'a [u8],
}

impl<'a> Reply<'a> {
    pub fn read(buf: &'a [u8]) -> Result<Self, Error> {
        match buf {
            [op, seq, status, data @ ..] => Ok(Reply { op: *op, seq: *seq, status: *status, data }),
            _ => Err(Error::Short),
        }
    }

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let n = 3 + self.data.len();
        let b = buf.get_mut(..n).ok_or(Error::NoRoom)?;
        b[0] = self.op;
        b[1] = self.seq;
        b[2] = self.status;
        b[3..].copy_from_slice(self.data);
        Ok(n)
    }
}

// ------------------------------------------------------------------ загрузчик

/// Переход в ПЗУ-загрузчик: кадр класса 14 на адрес узла, канал 0, ровно эти
/// 4 байта. Узел отвечает тем же на канале 1 и уходит в загрузчик. Широковещательно
/// не принимается: в загрузчике на шине должен быть один узел.
pub const BOOT_MAGIC: [u8; 4] = *b"BOOT";

/// Кадр - команда перейти в загрузчик именно этому узлу.
pub fn is_boot_request(id: Id, me: u8, data: &[u8]) -> bool {
    id.class == Class::Boot && id.node == me && id.channel == 0 && data.get(..4) == Some(&BOOT_MAGIC[..])
}

// ------------------------------------------------------------------ вольтметр

/// Каналы измерений вольтметра (поле «канал» кадров класса 3).
pub mod volt_ch {
    /// Постоянное напряжение, `VoltSample`.
    pub const DC: u8 = 0;
    /// Что за провод под щупом, `WireReport`. Шлётся, когда вывод меняется.
    pub const WIRE: u8 = 1;
    /// Заголовок осциллограммы, `ScopeHead`.
    pub const SCOPE_HEAD: u8 = 2;
    /// Отсчёты осциллограммы, `ScopeChunk`.
    pub const SCOPE_DATA: u8 = 3;
}

// ------------------------------------------------------------------ осциллограмма

/// Отсчёт осциллограммы - `i16` в единицах 10 мВ (±327 В: хватает с запасом,
/// шаг АЦП вольтметра на щупах - около 21 мВ).
pub const SCOPE_UNIT_MV: i32 = 10;
/// Окно узла - отсчётов АЦП.
pub const SCOPE_WINDOW: usize = 8192;

pub mod scope_flag {
    /// Найден фронт вверх через середину размаха: он стоит на `trig`.
    pub const TRIGGERED: u8 = 0x01;
    /// Вне диапазона ±43 В где-то в окне.
    pub const OVER: u8 = 0x02;
}

/// мВ -> отсчёт осциллограммы, с округлением.
pub fn scope_units(mv: i32) -> i16 {
    let h = if mv < 0 { -SCOPE_UNIT_MV / 2 } else { SCOPE_UNIT_MV / 2 };
    ((mv + h) / SCOPE_UNIT_MV).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Заголовок осциллограммы (измерение, канал `SCOPE_HEAD`). Идёт первым.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ScopeHead {
    /// Номер снимка - из ответа на `VOLT_SCOPE`, повторяется в каждом куске.
    pub shot: u8,
    pub flags: u8,
    /// Сколько точек придёт.
    pub count: u16,
    /// Частота точек (после прореживания), мГц.
    pub rate_mhz: u32,
    /// Номер точки, на которой фронт синхронизации.
    pub trig: u16,
}

impl ScopeHead {
    pub const LEN: usize = 10;

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let b = buf.get_mut(..Self::LEN).ok_or(Error::NoRoom)?;
        b[0] = self.shot;
        b[1] = self.flags;
        b[2..4].copy_from_slice(&self.count.to_le_bytes());
        b[4..8].copy_from_slice(&self.rate_mhz.to_le_bytes());
        b[8..10].copy_from_slice(&self.trig.to_le_bytes());
        Ok(Self::LEN)
    }

    pub fn read(buf: &[u8]) -> Result<Self, Error> {
        let b = buf.get(..Self::LEN).ok_or(Error::Short)?;
        Ok(ScopeHead {
            shot: b[0],
            flags: b[1],
            count: u16::from_le_bytes([b[2], b[3]]),
            rate_mhz: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            trig: u16::from_le_bytes([b[8], b[9]]),
        })
    }
}

/// Кусок осциллограммы (измерение, канал `SCOPE_DATA`): снимок, сколько точек,
/// номер первой, точки `i16`. До `PER_FRAME` точек - кадр 64 байта.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeChunk<'a> {
    pub shot: u8,
    pub first: u16,
    raw: &'a [u8],
}

impl<'a> ScopeChunk<'a> {
    pub const PER_FRAME: usize = 30;

    pub fn write(shot: u8, first: u16, points: &[i16], buf: &mut [u8]) -> Result<usize, Error> {
        if points.len() > Self::PER_FRAME {
            return Err(Error::NoRoom);
        }
        let n = 4 + 2 * points.len();
        let b = buf.get_mut(..n).ok_or(Error::NoRoom)?;
        b[0] = shot;
        b[1] = points.len() as u8;
        b[2..4].copy_from_slice(&first.to_le_bytes());
        for (i, p) in points.iter().enumerate() {
            b[4 + 2 * i..6 + 2 * i].copy_from_slice(&p.to_le_bytes());
        }
        Ok(n)
    }

    pub fn read(buf: &'a [u8]) -> Result<Self, Error> {
        let [shot, n, f0, f1, rest @ ..] = buf else { return Err(Error::Short) };
        let n = *n as usize;
        if n > Self::PER_FRAME {
            return Err(Error::Short);
        }
        let raw = rest.get(..2 * n).ok_or(Error::Short)?;
        Ok(ScopeChunk { shot: *shot, first: u16::from_le_bytes([*f0, *f1]), raw })
    }

    pub fn len(&self) -> usize {
        self.raw.len() / 2
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    pub fn points(&self) -> impl Iterator<Item = i16> + 'a {
        self.raw.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]]))
    }
}

/// Что за провод под щупом.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(u8)]
pub enum WireKind {
    /// Сигнал есть, но ни на что не похож.
    Unknown = 0,
    /// Около нуля: масса, обрыв или щупы на одной точке.
    Zero = 1,
    /// Постоянное напряжение (питание, датчик) - `mean_mv`.
    Dc = 2,
    /// ШИМ: `rate` - частота в мГц, `duty` - заполнение в промилле.
    Pwm = 3,
    /// CAN, провод CANH (покой 2.5 В, доминант вверх), `rate` - бит/с.
    CanH = 4,
    /// CAN, провод CANL (покой 2.5 В, доминант вниз), `rate` - бит/с.
    CanL = 5,
    /// LIN (есть поле break), `rate` - бит/с.
    Lin = 6,
    /// K-line, 10.4 кбит/с без break.
    KLine = 7,
    /// Последовательные данные с уровнями не CAN и не LIN/K-line, `rate` - бит/с.
    Serial = 8,
    /// Переменное напряжение без двух устойчивых уровней, `rate` - частота в мГц.
    Ac = 9,
}

impl WireKind {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => WireKind::Zero,
            2 => WireKind::Dc,
            3 => WireKind::Pwm,
            4 => WireKind::CanH,
            5 => WireKind::CanL,
            6 => WireKind::Lin,
            7 => WireKind::KLine,
            8 => WireKind::Serial,
            9 => WireKind::Ac,
            _ => WireKind::Unknown,
        }
    }
}

pub mod wire_flag {
    /// Выход за диапазон ±43 В.
    pub const OVER: u8 = 0x01;
    /// Последовательный сигнал сейчас молчит; отчёт - последний, когда он был.
    pub const HELD: u8 = 0x02;
    /// Постоянное с короткими выбросами.
    pub const NOISY: u8 = 0x04;
}

/// Вывод распознавания (класс 3, узел 2, канал 1; и ответ на `VOLT_WIRE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WireReport {
    pub kind: WireKind,
    pub flags: u8,
    /// Среднее за окно, мВ.
    pub mean_mv: i32,
    /// Нижний и верхний уровни, мВ (у постоянного - минимум и максимум).
    pub low_mv: i32,
    pub high_mv: i32,
    /// Бит/с для данных, мГц для ШИМ и переменного; 0 - не применимо.
    pub rate: u32,
    /// Доля времени на верхнем уровне, промилле.
    pub duty: u16,
}

impl WireReport {
    pub const LEN: usize = 20;

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let b = buf.get_mut(..Self::LEN).ok_or(Error::NoRoom)?;
        b[0] = self.kind as u8;
        b[1] = self.flags;
        b[2..6].copy_from_slice(&self.mean_mv.to_le_bytes());
        b[6..10].copy_from_slice(&self.low_mv.to_le_bytes());
        b[10..14].copy_from_slice(&self.high_mv.to_le_bytes());
        b[14..18].copy_from_slice(&self.rate.to_le_bytes());
        b[18..20].copy_from_slice(&self.duty.to_le_bytes());
        Ok(Self::LEN)
    }

    pub fn read(buf: &[u8]) -> Result<Self, Error> {
        let b = buf.get(..Self::LEN).ok_or(Error::Short)?;
        let i = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Ok(WireReport {
            kind: WireKind::from_u8(b[0]),
            flags: b[1],
            mean_mv: i(2),
            low_mv: i(6),
            high_mv: i(10),
            rate: u32::from_le_bytes([b[14], b[15], b[16], b[17]]),
            duty: u16::from_le_bytes([b[18], b[19]]),
        })
    }
}

/// Измерение вольтметра (класс 3, узел 2, канал 0; и ответ на `VOLT_READ`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct VoltSample {
    /// Счётчик измерений - видно пропуски.
    pub seq: u8,
    /// Флаги `volt_flag::*`.
    pub flags: u8,
    /// Напряжение между щупами, мВ.
    pub mv: i32,
    /// Измеренная опора 1.65 В, мВ - для контроля.
    pub vref_mv: u16,
    /// Сколько отсчётов АЦП усреднено.
    pub samples: u16,
}

pub mod volt_flag {
    /// Выход за диапазон (±43 В): показание неверно.
    pub const OVER: u8 = 0x01;
    /// Ноль не откалиброван (`VOLT_ZERO` ещё не выполнялся).
    pub const NO_ZERO: u8 = 0x02;
}

impl VoltSample {
    pub const LEN: usize = 10;

    pub fn write(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let b = buf.get_mut(..Self::LEN).ok_or(Error::NoRoom)?;
        b[0] = self.seq;
        b[1] = self.flags;
        b[2..6].copy_from_slice(&self.mv.to_le_bytes());
        b[6..8].copy_from_slice(&self.vref_mv.to_le_bytes());
        b[8..10].copy_from_slice(&self.samples.to_le_bytes());
        Ok(Self::LEN)
    }

    pub fn read(buf: &[u8]) -> Result<Self, Error> {
        let b = buf.get(..Self::LEN).ok_or(Error::Short)?;
        Ok(VoltSample {
            seq: b[0],
            flags: b[1],
            mv: i32::from_le_bytes([b[2], b[3], b[4], b[5]]),
            vref_mv: u16::from_le_bytes([b[6], b[7]]),
            samples: u16::from_le_bytes([b[8], b[9]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_layout() {
        // вольтметр, периодическое измерение, канал 0: 3<<7 | 2<<3
        assert_eq!(Id::new(Class::Measure, node::VOLT, 0).raw(), 0x190);
        assert_eq!(Id::new(Class::Discover, node::BROADCAST, 0).raw(), 0x780);
        assert_eq!(Id::new(Class::Discover, 15, 7).raw(), 0x7ff);
        for raw in 0..=0x7ffu16 {
            if let Some(id) = Id::from_raw(raw) {
                assert_eq!(id.raw(), raw);
            }
        }
        assert_eq!(Id::from_raw(0x800), None);
        assert_eq!(Id::from_raw(4 << 7), None); // класс 4 не определён
    }

    #[test]
    fn priority_order() {
        // меньший идентификатор выигрывает арбитраж: авария > команда > ответ > измерение
        let a = Id::new(Class::Alarm, 15, 7).raw();
        let c = Id::new(Class::Command, 0, 0).raw();
        let r = Id::new(Class::Reply, 0, 0).raw();
        let m = Id::new(Class::Measure, 0, 0).raw();
        assert!(a < c && c < r && r < m);
    }

    #[test]
    fn addressing() {
        let to_volt = Id::new(Class::Command, node::VOLT, 0);
        assert!(to_volt.is_for(node::VOLT));
        assert!(!to_volt.is_for(node::CAN_GW));
        assert!(Id::new(Class::Discover, node::BROADCAST, 0).is_for(node::LIN_GW));
    }

    #[test]
    fn fd_lengths() {
        assert_eq!(fd_len(0), Some(0));
        assert_eq!(fd_len(8), Some(8));
        assert_eq!(fd_len(9), Some(12));
        assert_eq!(fd_len(NodeInfo::LEN), Some(20));
        assert_eq!(fd_len(64), Some(64));
        assert_eq!(fd_len(65), None);
    }

    #[test]
    fn node_info_roundtrip() {
        let i = NodeInfo {
            proto: PROTO_VERSION,
            node: 5,
            fw: [0, 1, 2],
            uid: [7; 12],
            kind: node::VOLT,
            flags: node_flag::ADDR_CONFLICT,
        };
        let mut b = [0u8; 20];
        assert_eq!(i.write(&mut b), Ok(19));
        assert_eq!(fd_len(NodeInfo::LEN), Some(20));
        assert_eq!(NodeInfo::read(&b), Ok(i));
        assert_eq!(NodeInfo::read(&b[..18]), Err(Error::Short));
        assert_eq!(i.write(&mut b[..18]), Err(Error::NoRoom));
    }

    #[test]
    fn twins() {
        let me = node::VOLT;
        // чужой ответ, измерение, ответ на поиск с моим адресом - двойник
        assert!(sent_by(Id::new(Class::Reply, me, 0), me));
        assert!(sent_by(Id::new(Class::Measure, me, 3), me));
        assert!(sent_by(Id::new(Class::Discover, me, 5), me));
        assert!(sent_by(Id::new(Class::Boot, me, 1), me));
        // команда мне, поиск от мастера, кадры загрузчика - нет
        assert!(!sent_by(Id::new(Class::Command, me, 0), me));
        assert!(!sent_by(Id::new(Class::Boot, me, 0), me));
        assert!(!sent_by(Id::new(Class::Reply, node::CAN_GW, 0), me));
        for raw in 0..=0xffu16 {
            if let Some(id) = Id::from_raw(raw) {
                assert!(!sent_by(id, me), "{raw:#x}");
            }
        }
        assert!(node::assignable(2) && node::assignable(15));
        assert!(!node::assignable(0) && !node::assignable(node::MASTER) && !node::assignable(16));
    }

    #[test]
    fn discover_slots_spread() {
        // номера кристаллов одной партии различаются в немногих байтах
        let mut same = 0;
        let mut uid = [0x31u8, 0, 0x42, 0x50, 0x0d, 0x50, 0x4b, 0x33, 0x20, 0x34, 0x37, 0];
        let mut prev = discover_slot(&uid);
        for i in 1..=200u8 {
            uid[11] = i;
            uid[0] = i / 7;
            let s = discover_slot(&uid);
            assert!(s.0 < 8 && s.1 < 100);
            same += (s == prev) as u32;
            prev = s;
        }
        assert!(same <= 3, "{same}");
    }

    #[test]
    fn scope_roundtrip() {
        let h = ScopeHead { shot: 7, flags: scope_flag::TRIGGERED, count: 8192, rate_mhz: 2_285_714_000, trig: 2048 };
        let mut b = [0u8; 64];
        assert_eq!(h.write(&mut b), Ok(10));
        assert_eq!(ScopeHead::read(&b), Ok(h));

        let pts: [i16; 30] = core::array::from_fn(|i| i as i16 * 1000 - 15_000);
        assert_eq!(ScopeChunk::write(7, 8190, &pts, &mut b), Ok(64));
        let c = ScopeChunk::read(&b).unwrap();
        assert_eq!((c.shot, c.first, c.len()), (7, 8190, 30));
        assert!(c.points().eq(pts.iter().copied()));
        assert_eq!(ScopeChunk::write(7, 0, &[0; 31], &mut b), Err(Error::NoRoom));

        // хвост: 2 точки в кадре 8 байт
        let n = ScopeChunk::write(1, 30, &[-1, 1], &mut b).unwrap();
        assert_eq!(fd_len(n), Some(8));
        let c = ScopeChunk::read(&b[..8]).unwrap();
        assert!(c.points().eq([-1, 1]));
        assert_eq!(ScopeChunk::read(&[1, 3, 0, 0, 1, 0]), Err(Error::Short));

        assert_eq!(scope_units(12_345), 1235);
        assert_eq!(scope_units(-12_344), -1234);
        assert_eq!(scope_units(-5), -1);
        assert_eq!(scope_units(4), 0);
    }

    #[test]
    fn command_reply_roundtrip() {
        let mut b = [0u8; 64];
        let c = Command { op: op::VOLT_PERIOD, seq: 9, args: &100u16.to_le_bytes() };
        let n = c.write(&mut b).unwrap();
        assert_eq!(&b[..n], &[0x40, 9, 100, 0]);
        assert_eq!(Command::read(&b[..n]), Ok(c));
        assert_eq!(Command::read(&[1]), Err(Error::Short));

        let r = Reply { op: op::PING, seq: 9, status: Status::Ok as u8, data: &[] };
        let n = r.write(&mut b).unwrap();
        assert_eq!(&b[..n], &[1, 9, 0]);
        assert_eq!(Reply::read(&b[..n]), Ok(r));
    }

    #[test]
    fn boot_request() {
        let id = Id::new(Class::Boot, node::VOLT, 0);
        assert!(is_boot_request(id, node::VOLT, b"BOOT"));
        assert!(!is_boot_request(id, node::CAN_GW, b"BOOT"));
        assert!(!is_boot_request(Id::new(Class::Boot, node::BROADCAST, 0), node::VOLT, b"BOOT"));
        assert!(!is_boot_request(id, node::VOLT, b"BOO"));
        assert!(!is_boot_request(Id::new(Class::Boot, node::VOLT, 1), node::VOLT, b"BOOT"));
    }

    #[test]
    fn volt_sample_roundtrip() {
        let s = VoltSample { seq: 200, flags: volt_flag::NO_ZERO, mv: -12_345, vref_mv: 1650, samples: 256 };
        let mut b = [0u8; 12];
        assert_eq!(s.write(&mut b), Ok(10));
        assert_eq!(VoltSample::read(&b), Ok(s));
    }

    #[test]
    fn wire_report_roundtrip() {
        let w = WireReport {
            kind: WireKind::Pwm,
            flags: wire_flag::NOISY,
            mean_mv: 4_000,
            low_mv: -20,
            high_mv: 12_400,
            rate: 150_000,
            duty: 320,
        };
        let mut b = [0u8; 20];
        assert_eq!(w.write(&mut b), Ok(20));
        assert_eq!(WireReport::read(&b), Ok(w));
        assert_eq!(fd_len(WireReport::LEN), Some(20));
        assert_eq!(WireKind::from_u8(200), WireKind::Unknown);
    }
}
