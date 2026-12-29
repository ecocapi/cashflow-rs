//! Cash-flow schedules of a block of deals: built once, then read by every valuation,
//! kept in a store between runs and shown to users.
//!
//! A block is addressed by its content (deals, indicators, settings), so the same portfolio
//! with the same settings finds its schedules again, and any change leads to a new key.

use crate::domain::cashflow::{build_cashflows, CalcConfig};
use crate::domain::dates::{Date, DateExt};
use crate::domain::error::{bail, Error, Result};
use crate::domain::indicators::IndicatorHistory;
use crate::domain::model::{Deal, EventType};
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::io::Read;

/// Bump when the encoding or the schedule rules change: old entries are then never read.
const VERSION: u32 = 2;
/// Higher zstd levels take longer and save almost nothing on these columns.
const ZSTD_LEVEL: i32 = 1;
/// Balances below this are an exact payoff (same rule as `build_cashflows`).
const PAID_OFF: f64 = 1e-8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowKind {
    Principal,
    Prepayment,
    Interest,
    Subsidy,
}

const KINDS: [FlowKind; 4] = [
    FlowKind::Principal,
    FlowKind::Prepayment,
    FlowKind::Interest,
    FlowKind::Subsidy,
];

/// One payment: days from the deal's report date, what it is, the amount.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Flow {
    pub day: i32,
    pub kind: FlowKind,
    pub amount: f64,
}

impl Flow {
    fn is_principal(&self) -> bool {
        matches!(self.kind, FlowKind::Principal | FlowKind::Prepayment)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct ScheduleBlock {
    ids: Vec<i64>,
    report_dates: Vec<Date>,
    outstanding: Vec<f64>,
    /// End of each deal's flows in `stamps` and `amounts`.
    ends: Vec<u32>,
    /// `day << 2 | kind`.
    stamps: Vec<i32>,
    amounts: Vec<f64>,
    /// `(position in the block, error)` of deals without a schedule.
    pub failures: Vec<(u32, String)>,
}

impl ScheduleBlock {
    pub fn build(deals: &[Deal], indicators: &IndicatorHistory, cfg: &CalcConfig) -> Self {
        let mut b = Self::default();
        for (i, deal) in deals.iter().enumerate() {
            b.ids.push(deal.deal_id);
            b.report_dates.push(deal.report_date);
            b.outstanding.push(deal.outstanding_principal);
            match build_cashflows(deal, indicators, cfg) {
                Ok(flows) => {
                    for cf in &flows {
                        let (kind, amount) = match cf.event_type {
                            EventType::Principal => (FlowKind::Principal, cf.principal_cf),
                            EventType::Prepayment => (FlowKind::Prepayment, cf.principal_cf),
                            EventType::Interest => (FlowKind::Interest, cf.interest_cf),
                            EventType::SubPayment => (FlowKind::Subsidy, cf.interest_cf),
                            // a rate reset pays nothing
                            EventType::Repricing | EventType::SubRepricing => continue,
                        };
                        let day = deal.report_date.days_until(cf.cashflow_date);
                        b.stamps.push(day << 2 | kind as i32);
                        b.amounts.push(amount);
                    }
                }
                Err(e) => b.failures.push((i as u32, e.to_string())),
            }
            b.ends.push(b.stamps.len() as u32);
        }
        b
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Memory taken by the schedules.
    pub fn bytes(&self) -> usize {
        self.ids.len() * 24 + self.stamps.len() * 12
    }

    pub fn position(&self, deal_id: i64) -> Option<usize> {
        self.ids.binary_search(&deal_id).ok()
    }

    pub fn report_date(&self, i: usize) -> Date {
        self.report_dates[i]
    }

    pub fn outstanding(&self, i: usize) -> f64 {
        self.outstanding[i]
    }

    pub fn failure(&self, i: usize) -> Option<&str> {
        self.failures
            .iter()
            .find(|(k, _)| *k as usize == i)
            .map(|(_, e)| e.as_str())
    }

    /// Payments of the deal at position `i`, in date order.
    pub fn flows(&self, i: usize) -> impl Iterator<Item = Flow> + '_ {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let range = start..self.ends[i] as usize;
        self.stamps[range.clone()]
            .iter()
            .zip(&self.amounts[range])
            .map(|(stamp, amount)| Flow {
                day: stamp >> 2,
                kind: KINDS[(stamp & 3) as usize],
                amount: *amount,
            })
    }

    /// Outstanding principal after the payments on or before `on`.
    pub fn balance_on(&self, i: usize, on: Date) -> f64 {
        let last = self.report_dates[i].days_until(on);
        self.flows(i)
            .take_while(|f| f.day <= last)
            .filter(Flow::is_principal)
            .fold(self.outstanding[i], |balance, f| pay(balance, f.amount))
    }

    /// Days from the report date to the last payment.
    pub fn last_day(&self, i: usize) -> i32 {
        self.flows(i).last().map_or(0, |f| f.day)
    }

    /// Version, then a zstd frame with a checksum: the counts, the columns and the failures.
    /// Days are kept as steps from the previous payment, amounts as differences from
    /// [`Forecast`]: both are mostly zero bytes, which `put_column` places together.
    pub fn encode(&self) -> Vec<u8> {
        let mut steps = Vec::with_capacity(self.stamps.len());
        let mut misses = Vec::with_capacity(self.amounts.len());
        let mut start = 0;
        for (end, outstanding) in self.ends.iter().zip(&self.outstanding) {
            let range = start..*end as usize;
            start = range.end;
            let (mut last, mut forecast) = (0, Forecast::new(*outstanding));
            for (stamp, amount) in self.stamps[range.clone()].iter().zip(&self.amounts[range]) {
                steps.push(stamp.wrapping_sub(last));
                last = *stamp;
                misses.push(miss(forecast.next(*stamp), *amount));
                forecast.paid(*stamp, *amount);
            }
        }
        let mut raw = Vec::with_capacity(self.bytes() + 64);
        for n in [self.ids.len() as u32, self.stamps.len() as u32] {
            raw.extend(n.to_le_bytes());
        }
        put_column(&mut raw, &self.ids, |v| v.to_le_bytes());
        put_column(&mut raw, &self.report_dates, |d| {
            d.num_days_from_ce().to_le_bytes()
        });
        put_column(&mut raw, &self.outstanding, |v| v.to_le_bytes());
        put_column(&mut raw, &self.ends, |v| v.to_le_bytes());
        put_column(&mut raw, &steps, |v| v.to_le_bytes());
        put_column(&mut raw, &misses, |v| v.to_le_bytes());
        for (i, error) in &self.failures {
            raw.extend(i.to_le_bytes());
            raw.extend((error.len() as u32).to_le_bytes());
            raw.extend(error.as_bytes());
        }
        let mut out = VERSION.to_le_bytes().to_vec();
        out.extend(pack(&raw).expect("packing in memory"));
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader(bytes);
        if r.u32()? != VERSION {
            bail!("stored cash flows have another version");
        }
        // grows with what is really unpacked: a size written in damaged data is not trusted
        let mut raw = Vec::with_capacity(r.0.len() * 8);
        zstd::Decoder::with_buffer(r.0)
            .and_then(|mut d| d.read_to_end(&mut raw))
            .map_err(|_| broken())?;
        let mut r = Reader(&raw);
        let (deals, flows) = (r.u32()? as usize, r.u32()? as usize);
        let mut b = Self {
            ids: r.column(deals, i64::from_le_bytes)?,
            report_dates: r
                .column(deals, i32::from_le_bytes)?
                .into_iter()
                .map(|d| Date::from_num_days_from_ce_opt(d).ok_or_else(broken))
                .collect::<Result<_>>()?,
            outstanding: r.column(deals, f64::from_le_bytes)?,
            ends: r.column(deals, u32::from_le_bytes)?,
            stamps: r.column(flows, i32::from_le_bytes)?,
            amounts: Vec::with_capacity(flows),
            failures: Vec::new(),
        };
        let misses = r.column(flows, u64::from_le_bytes)?;
        if b.ends.windows(2).any(|w| w[0] > w[1])
            || b.ends.last().map_or(0, |e| *e as usize) != flows
        {
            return Err(broken());
        }
        let mut start = 0;
        for (end, outstanding) in b.ends.iter().zip(&b.outstanding) {
            let range = start..*end as usize;
            start = range.end;
            let (mut last, mut forecast) = (0, Forecast::new(*outstanding));
            for (stamp, miss) in b.stamps[range.clone()].iter_mut().zip(&misses[range]) {
                last = stamp.wrapping_add(last);
                *stamp = last;
                let amount = hit(forecast.next(last), *miss);
                forecast.paid(last, amount);
                b.amounts.push(amount);
            }
        }
        while !r.0.is_empty() {
            let i = r.u32()?;
            let len = r.u32()? as usize;
            let text = std::str::from_utf8(r.take(len)?).map_err(|_| broken())?;
            if i as usize >= deals {
                return Err(broken());
            }
            b.failures.push((i, text.to_string()));
        }
        Ok(b)
    }
}

fn pack(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut c = zstd::bulk::Compressor::new(ZSTD_LEVEL)?;
    c.include_checksum(true)?;
    c.compress(raw)
}

fn broken() -> Error {
    Error::new("stored cash flows are damaged")
}

/// Guesses the next amount of a deal from the ones before it. A regular loan is guessed up to
/// the last bits; a wrong guess only takes more space.
struct Forecast {
    balance: f64,
    day: i32,
    /// Principal and interest of `day` and of the payment day before it.
    payment: f64,
    last_payment: f64,
    /// By kind: the last amount per unit of `base`, and its day.
    rates: [f64; 4],
    days: [i32; 4],
}

impl Forecast {
    fn new(balance: f64) -> Self {
        Self {
            balance,
            day: 0,
            payment: 0.0,
            last_payment: 0.0,
            rates: [0.0; 4],
            days: [0; 4],
        }
    }

    /// Prepayments go with the balance, interest with the balance and time.
    fn base(&self, day: i32, kind: FlowKind) -> f64 {
        match kind {
            FlowKind::Principal | FlowKind::Prepayment => self.balance,
            FlowKind::Interest | FlowKind::Subsidy => {
                self.balance * day.wrapping_sub(self.days[kind as usize]) as f64
            }
        }
    }

    #[inline]
    fn next(&mut self, stamp: i32) -> f64 {
        let (day, kind) = (stamp >> 2, KINDS[(stamp & 3) as usize]);
        if day != self.day {
            self.day = day;
            self.last_payment = self.payment;
            self.payment = 0.0;
        }
        let guess = match kind {
            // an annuity pays the same sum every time
            FlowKind::Principal => self.last_payment - self.payment,
            _ => self.rates[kind as usize] * self.base(day, kind),
        };
        // the bits of a NaN may differ between processors
        if guess.is_finite() {
            guess
        } else {
            0.0
        }
    }

    #[inline]
    fn paid(&mut self, stamp: i32, amount: f64) {
        let (day, kind) = (stamp >> 2, KINDS[(stamp & 3) as usize]);
        if kind != FlowKind::Principal {
            self.rates[kind as usize] = amount / self.base(day, kind);
            self.days[kind as usize] = day;
        }
        match kind {
            FlowKind::Principal => {
                self.payment += amount;
                self.balance -= amount;
            }
            FlowKind::Prepayment => {
                // the next payments shrink together with the balance
                let after = self.balance - amount;
                self.payment *= after / self.balance;
                self.balance = after;
            }
            FlowKind::Interest => self.payment += amount,
            FlowKind::Subsidy => {}
        }
    }
}

/// Distance between the bits of two numbers, small for close ones; the sign is the lowest bit.
fn miss(guess: f64, amount: f64) -> u64 {
    let d = amount.to_bits().wrapping_sub(guess.to_bits()) as i64;
    (d << 1 ^ d >> 63) as u64
}

fn hit(guess: f64, miss: u64) -> f64 {
    let d = miss >> 1 ^ (miss & 1).wrapping_neg();
    f64::from_bits(guess.to_bits().wrapping_add(d))
}

/// First bytes of all values, then second bytes and so on: similar bytes pack better.
fn put_column<const N: usize, T>(out: &mut Vec<u8>, values: &[T], f: fn(&T) -> [u8; N]) {
    let start = out.len();
    out.resize(start + values.len() * N, 0);
    for (i, value) in values.iter().enumerate() {
        for (k, byte) in f(value).into_iter().enumerate() {
            out[start + k * values.len() + i] = byte;
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or_else(broken)?;
        self.0 = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(self.column(1, u32::from_le_bytes)?[0])
    }

    fn column<const N: usize, T>(&mut self, n: usize, f: fn([u8; N]) -> T) -> Result<Vec<T>> {
        let bytes = self.take(n * N)?;
        let parts: [&[u8]; N] = std::array::from_fn(|k| &bytes[k * n..(k + 1) * n]);
        Ok((0..n)
            .map(|i| f(std::array::from_fn(|k| parts[k][i])))
            .collect())
    }
}

fn pay(balance: f64, principal: f64) -> f64 {
    let after = balance - principal;
    if after.abs() < PAID_OFF {
        0.0
    } else {
        after
    }
}

/// Sums of one period; `balance` is the outstanding principal at its end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Payments {
    pub principal: f64,
    pub prepayment: f64,
    pub interest: f64,
    pub subsidy: f64,
}

impl Payments {
    pub fn add(&mut self, kind: FlowKind, amount: f64) {
        match kind {
            FlowKind::Principal => self.principal += amount,
            FlowKind::Prepayment => self.prepayment += amount,
            FlowKind::Interest => self.interest += amount,
            FlowKind::Subsidy => self.subsidy += amount,
        }
    }

    pub fn merge(&mut self, other: &Payments) {
        self.principal += other.principal;
        self.prepayment += other.prepayment;
        self.interest += other.interest;
        self.subsidy += other.subsidy;
    }
}

/// Payments by calendar month (`year * 12 + month0`).
pub type Months = BTreeMap<i32, Payments>;

pub fn add_months(months: &mut Months, block: &ScheduleBlock) {
    for i in 0..block.len() {
        let report = block.report_date(i);
        // flows are in date order: look the month up only when the date changes
        let (mut day, mut month) = (i32::MIN, 0);
        for f in block.flows(i) {
            if f.day != day {
                let date = report.add_days(f.day);
                (day, month) = (f.day, date.year() * 12 + date.month0() as i32);
            }
            months.entry(month).or_default().add(f.kind, f.amount);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeriodRow {
    /// Payment date, or the first day of the month in a portfolio profile.
    pub date: String,
    #[serde(flatten)]
    pub paid: Payments,
    /// Outstanding principal after the period.
    pub balance: f64,
}

/// Rows with a running balance; `outstanding` is the balance before the first one.
pub fn with_balance(
    outstanding: f64,
    rows: impl IntoIterator<Item = (Date, Payments)>,
) -> Vec<PeriodRow> {
    let mut balance = outstanding;
    rows.into_iter()
        .map(|(date, paid)| {
            balance = pay(pay(balance, paid.principal), paid.prepayment);
            PeriodRow {
                date: date.to_string(),
                paid,
                balance,
            }
        })
        .collect()
}

/// Schedule of one deal for display, one row per payment date.
pub fn deal_rows(block: &ScheduleBlock, i: usize) -> Vec<PeriodRow> {
    let mut days: BTreeMap<i32, Payments> = BTreeMap::new();
    for f in block.flows(i) {
        days.entry(f.day).or_default().add(f.kind, f.amount);
    }
    let report = block.report_date(i);
    with_balance(
        block.outstanding(i),
        days.into_iter()
            .map(|(day, paid)| (report.add_days(day), paid)),
    )
}

/// Cash flows of a whole portfolio as kept in the store.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CashflowSet {
    pub id: String,
    pub report_date: String,
    /// Deals with a schedule.
    pub deals: usize,
    pub failed: usize,
    pub outstanding: f64,
    pub months: Vec<PeriodRow>,
    /// Deals are sorted by id; each block covers `first..=last`.
    pub blocks: Vec<BlockRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockRef {
    pub key: String,
    pub first: i64,
    pub last: i64,
}

impl CashflowSet {
    pub fn block_of(&self, deal_id: i64) -> Option<&BlockRef> {
        let i = self.blocks.partition_point(|b| b.last < deal_id);
        self.blocks.get(i).filter(|b| b.first <= deal_id)
    }
}

/// Where schedules live between requests and runs.
pub trait CashflowStore: Send + Sync {
    /// `None`: never stored or already dropped.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    fn put(&self, key: &str, value: &[u8]) -> Result<()>;
}

pub fn set_key(id: &str) -> String {
    format!("set:{id}")
}

pub fn load_set(store: &dyn CashflowStore, id: &str) -> Result<Option<CashflowSet>> {
    store
        .get(&set_key(id))?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| broken()))
        .transpose()
}

pub fn load_block(store: &dyn CashflowStore, key: &str) -> Result<Option<ScheduleBlock>> {
    store
        .get(key)?
        .map(|bytes| ScheduleBlock::decode(&bytes))
        .transpose()
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.update(s.as_bytes());
        Ok(())
    }
}

fn finish(h: HashWriter) -> String {
    h.0.finalize()[..16]
        .iter()
        .fold(String::with_capacity(32), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Everything besides the deals that schedules depend on.
pub fn settings_key(indicators: &IndicatorHistory, cfg: &CalcConfig) -> String {
    let mut h = HashWriter(Sha256::new());
    let _ = write!(h, "{VERSION}|{}|{cfg:?}|", env!("CARGO_PKG_VERSION"));
    let _ = indicators.describe(&mut h);
    finish(h)
}

pub fn block_key(settings: &str, deals: &[Deal]) -> String {
    let mut h = HashWriter(Sha256::new());
    let _ = write!(h, "{settings}|{deals:?}");
    format!("block:{}", finish(h))
}

pub fn set_id(blocks: &[BlockRef]) -> String {
    let mut h = HashWriter(Sha256::new());
    for b in blocks {
        let _ = write!(h, "{}|", b.key);
    }
    finish(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odd_block() -> ScheduleBlock {
        let amounts = [
            0.0,
            -0.0,
            f64::MAX,
            f64::MIN,
            5e-324,
            f64::INFINITY,
            f64::NAN,
        ];
        let stamps = [0, 1, 2, 3, i32::MAX, i32::MIN, -1];
        let day = Date::from_num_days_from_ce_opt(738_000).unwrap();
        ScheduleBlock {
            ids: vec![i64::MIN, 7, i64::MAX],
            report_dates: vec![day; 3],
            outstanding: vec![0.0, f64::NAN, 1e6],
            ends: vec![7, 7, 14],
            stamps: stamps.iter().chain(stamps.iter().rev()).copied().collect(),
            amounts: amounts.iter().chain(&amounts).copied().collect(),
            failures: vec![(1, "нет ставки".into())],
        }
    }

    #[test]
    fn any_amounts_come_back_bit_for_bit() {
        let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        let block = odd_block();
        let back = ScheduleBlock::decode(&block.encode()).unwrap();
        assert_eq!(bits(&back.amounts), bits(&block.amounts));
        assert_eq!(bits(&back.outstanding), bits(&block.outstanding));
        assert_eq!(back.stamps, block.stamps);
        assert_eq!((back.ids, back.ends), (block.ids, block.ends));
        assert_eq!(back.failures, block.failures);
    }

    #[test]
    fn forged_counts_are_an_error() {
        let packed = |raw: &[u8]| [&VERSION.to_le_bytes()[..], &pack(raw).unwrap()].concat();
        let raw = zstd::decode_all(&odd_block().encode()[4..]).unwrap();
        assert!(ScheduleBlock::decode(&packed(&raw)).is_ok());
        for at in [0, 4] {
            for count in [0, 2, u32::MAX] {
                let mut raw = raw.clone();
                raw[at..at + 4].copy_from_slice(&count.to_le_bytes());
                assert!(ScheduleBlock::decode(&packed(&raw)).is_err());
            }
        }
        // a failure of a deal that is not in the block
        let mut block = odd_block();
        block.failures[0].0 = 3;
        assert!(ScheduleBlock::decode(&block.encode()).is_err());
    }
}
