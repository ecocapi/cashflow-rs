use crate::domain::dates::Date;
use crate::domain::error::{bail, Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

pub trait IndicatorSource: Sync {
    fn rate(&self, indicator: &str, fixing_date: Date, report_date: Date) -> Result<f64>;
}

#[derive(Clone, Debug)]
struct Series(Vec<(Date, f64)>);

impl Series {
    fn new(indicator: &str, mut points: Vec<(Date, f64)>) -> Result<Self> {
        if points.is_empty() {
            bail!("indicator {indicator}: empty series");
        }
        if points.iter().any(|(_, r)| !r.is_finite()) {
            bail!("indicator {indicator}: rates must be finite");
        }
        points.sort_by_key(|p| p.0);
        if points.windows(2).any(|w| w[0].0 == w[1].0) {
            bail!("indicator {indicator}: duplicate dates");
        }
        Ok(Self(points))
    }

    fn on(&self, date: Date) -> Option<f64> {
        let end = self.0.partition_point(|p| p.0 <= date);
        self.0[..end].last().map(|p| p.1)
    }
}

#[derive(Default, Clone, Debug)]
pub struct IndicatorHistory {
    series: HashMap<String, Series>,
    forecasts: HashMap<String, HashMap<Date, Series>>,
}

impl IndicatorHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, indicator: &str, points: Vec<(Date, f64)>) -> Result<()> {
        self.series
            .insert(indicator.to_string(), Series::new(indicator, points)?);
        Ok(())
    }

    /// Keep forecasts separate from observations, even for the same fixing date.
    pub fn insert_forecast(
        &mut self,
        indicator: &str,
        as_of: Date,
        points: Vec<(Date, f64)>,
    ) -> Result<()> {
        if points.iter().any(|(date, _)| *date <= as_of) {
            bail!("indicator {indicator}: forecast dates must be after {as_of}");
        }
        let series = Series::new(indicator, points)?;
        self.forecasts
            .entry(indicator.to_string())
            .or_default()
            .insert(as_of, series);
        Ok(())
    }

    /// Writes every series in a fixed order, so equal histories give equal text.
    pub fn describe(&self, out: &mut dyn fmt::Write) -> fmt::Result {
        let series: BTreeMap<_, _> = self.series.iter().collect();
        let forecasts: BTreeMap<_, BTreeMap<_, _>> = self
            .forecasts
            .iter()
            .map(|(code, curves)| (code, curves.iter().collect()))
            .collect();
        write!(out, "{series:?}|{forecasts:?}")
    }

    pub fn value_on(&self, indicator: &str, date: Date) -> Result<f64> {
        self.series
            .get(indicator)
            .ok_or_else(|| Error::new(format!("unsupported indicator: {indicator:?}")))?
            .on(date)
            .ok_or_else(|| Error::new(format!("{indicator} is unavailable on {date}")))
    }
}

impl IndicatorSource for IndicatorHistory {
    fn rate(&self, indicator: &str, fixing_date: Date, report_date: Date) -> Result<f64> {
        if fixing_date > report_date {
            if let Some(rate) = self
                .forecasts
                .get(indicator)
                .and_then(|curves| curves.get(&report_date))
                .and_then(|series| series.on(fixing_date))
            {
                return Ok(rate);
            }
        }
        self.value_on(indicator, fixing_date.min(report_date))
    }
}
