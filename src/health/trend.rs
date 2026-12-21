use crate::catalog::SmartSample;
use std::fmt::{self, Display, Formatter};

const DAY: i64 = 86400;
const RECENT: i64 = 7 * DAY;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum State {
    Ok = 0,
    Watch = 1,
    Act = 2,
}

impl Display for State {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ok => "ok",
            Self::Watch => "watch",
            Self::Act => "act",
        })
    }
}

#[derive(Debug)]
pub struct Assessment {
    pub state: State,
    pub reasons: Vec<String>,
}

type Reading = fn(&SmartSample) -> Option<u64>;

pub fn assess(samples: &[SmartSample]) -> Assessment {
    let mut findings = Vec::new();
    let Some(latest) = samples.last() else {
        return Assessment {
            state: State::Watch,
            reasons: vec!["no recent SMART sample".into()],
        };
    };
    let cutoff = latest.at.saturating_sub(RECENT);
    let recent = samples.partition_point(|sample| sample.at < cutoff);
    let counter_start = if samples.len() - recent < 2 {
        recent.saturating_sub(1)
    } else {
        recent
    };
    let history = &samples[..recent];
    let current = &samples[counter_start..];
    let mut comparable = false;

    for (id, label, urgent, sustained) in [
        (5, "reallocated sectors", 8, 3),
        (199, "interface CRC errors", 20, 6),
    ] {
        if let Some(growth) = counter(current, |sample| {
            sample.attributes.get(&id).and_then(|a| a.raw)
        }) {
            comparable = true;
            if growth.total > 0 {
                let state = if growth.total >= urgent
                    || (growth.changes >= 2 && growth.total >= sustained)
                {
                    State::Act
                } else {
                    State::Watch
                };
                findings.push((
                    state,
                    format!(
                        "{label} rose by {} in {:.1} days",
                        growth.total,
                        growth.days()
                    ),
                ));
            }
        }
    }

    let mechanics: [(Reading, _, _, _); 2] = [
        (|sample| sample.start_stop, "start-stop", 8.0, 32.0),
        (|sample| sample.load_cycles, "load-cycle", 50.0, 200.0),
    ];
    for (read, label, watch, act) in mechanics {
        if let Some(growth) = counter(current, read) {
            comparable = true;
            if growth.seconds < DAY / 2 || growth.per_day() < watch {
                continue;
            }
            let prior = counter(history, read).map_or(0.0, |growth| growth.per_day());
            let accelerated = growth.per_day() >= prior * 1.75;
            let state = if growth.per_day() >= act && (accelerated || growth.days() >= 2.0) {
                State::Act
            } else {
                State::Watch
            };
            findings.push((
                state,
                format!(
                    "{label} growth is {:.0}/day (earlier {:.0}/day)",
                    growth.per_day(),
                    prior
                ),
            ));
        }
    }

    let earlier = history.iter().filter_map(|sample| sample.temperature);
    let latest = samples[recent..]
        .iter()
        .rev()
        .filter_map(|sample| sample.temperature)
        .take(3);
    if let (Some(before), Some(after)) = (median_temperature(earlier), median_temperature(latest)) {
        comparable = true;
        let drift = after - before;
        if drift >= 4.0 {
            let state = if drift >= 8.0 {
                State::Act
            } else {
                State::Watch
            };
            findings.push((
                state,
                format!("median temperature rose {drift:.1} °C ({before:.1} → {after:.1} °C)"),
            ));
        }
    }

    findings.sort_by_key(|(state, _)| std::cmp::Reverse(*state));
    let state = findings
        .first()
        .map(|(state, _)| *state)
        .unwrap_or(if comparable { State::Ok } else { State::Watch });
    let reasons = if findings.is_empty() {
        vec![
            if comparable {
                "no adverse trend in recent samples"
            } else {
                "too few comparable SMART readings"
            }
            .into(),
        ]
    } else {
        findings.into_iter().map(|(_, reason)| reason).collect()
    };
    Assessment { state, reasons }
}

struct Growth {
    total: u64,
    seconds: i64,
    changes: usize,
}

impl Growth {
    fn days(&self) -> f64 {
        self.seconds as f64 / DAY as f64
    }
    fn per_day(&self) -> f64 {
        self.total as f64 / self.days()
    }
}

fn counter(samples: &[SmartSample], read: impl Fn(&SmartSample) -> Option<u64>) -> Option<Growth> {
    let mut points = samples
        .iter()
        .filter_map(|sample| Some((sample.at, read(sample)?)));
    let mut first = points.next()?;
    let mut last = first;
    let mut changes = 0;
    for point in points {
        if point.1 < last.1 {
            // Firmware resets and replaced counters should start a new comparison.
            first = point;
            changes = 0;
        } else if point.1 > last.1 {
            changes += 1;
        }
        last = point;
    }
    let seconds = last.0 - first.0;
    (seconds > 0).then_some(Growth {
        total: last.1 - first.1,
        seconds,
        changes,
    })
}

fn median_temperature(readings: impl Iterator<Item = i64>) -> Option<f64> {
    let mut values: Vec<_> = readings.collect();
    if values.len() < 2 {
        return None;
    }
    values.sort_unstable();
    let middle = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[middle - 1] as f64 + values[middle] as f64) / 2.0
    } else {
        values[middle] as f64
    })
}
