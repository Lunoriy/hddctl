//! Presentation only. All decisions about files, disk health and placement come from hddctl.
use crate::model::{Live, size};
use hddctl::{audit, devices::Spin};
use serde_json::Value;

pub fn quantity(n: u64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

pub struct Finding {
    pub name: String,
    pub description: String,
    pub season: Option<u32>,
    pub missing: u64,
    pub details: String,
}

impl Finding {
    pub fn read(show: audit::Show) -> anyhow::Result<Self> {
        // The core exposes structured findings through the same JSON contract as the CLI.
        let data = serde_json::to_value(&show)?;
        let mut output = Vec::new();
        show.write_details(&mut output)?;
        Ok(Self::summarize(
            show.show,
            &data,
            String::from_utf8(output)?,
        ))
    }

    fn summarize(name: String, data: &Value, details: String) -> Self {
        fn list(value: &Value) -> &[Value] {
            value.as_array().map_or(&[], Vec::as_slice)
        }
        let mut lines = Vec::new();
        let mut missing = 0;
        let mut season = None;
        for gap in list(&data["missing"]) {
            let previous = missing;
            let number = gap["season"].as_u64().unwrap_or_default() as u32;
            season.get_or_insert(number);
            let mut labels = Vec::new();
            for range in list(&gap["ranges"]) {
                if let (Some(first), Some(last)) = (range["first"].as_u64(), range["last"].as_u64())
                {
                    missing += last.saturating_sub(first) + 1;
                    labels.push(if first == last {
                        first.to_string()
                    } else {
                        format!("{first}–{last}")
                    });
                }
            }
            let noun = if missing - previous == 1 {
                "episode"
            } else {
                "episodes"
            };
            lines.push(format!(
                "Season {number} · Missing {noun} {}",
                labels.join(", ")
            ));
        }
        let episodes = list(&data["episodes"]);
        let duplicates = episodes.iter().filter(|e| e["duplicate"] == true).count();
        let alternatives = episodes
            .iter()
            .filter(|e| e["upgrade_candidates"] == true)
            .count();
        let specials = list(&data["specials"]);
        let broken = episodes
            .iter()
            .flat_map(|e| list(&e["files"]))
            .chain(list(&data["other_files"]))
            .chain(specials.iter().map(|s| &s["file"]))
            .filter(|f| !list(&f["problems"]).is_empty())
            .count();
        if duplicates > 0 {
            lines.push(format!(
                "Multiple copies of {}",
                quantity(duplicates as u64, "episode")
            ));
        }
        if alternatives > 0 {
            lines.push(format!(
                "Compare versions of {}",
                quantity(alternatives as u64, "episode")
            ));
        }
        if broken > 0 {
            lines.push(format!(
                "{} may not play correctly",
                quantity(broken as u64, "file")
            ));
        }
        if let Some(bytes) = data["storage"]["bytes"].as_u64() {
            lines.push(format!(
                "{} on {}",
                size(bytes.into()),
                quantity(
                    data["storage"]["disks"].as_object().map_or(0, |d| d.len()) as u64,
                    "drive"
                )
            ));
        }
        if !specials.is_empty() {
            lines.push(format!(
                "{} listed separately",
                quantity(specials.len() as u64, "special")
            ));
        }
        Self {
            name,
            description: lines.join("\n"),
            season,
            missing,
            details,
        }
    }
}

pub fn health(status: Option<&str>) -> &'static str {
    match status {
        Some(s) if s.starts_with("act ") => "Back up this drive soon",
        Some(s) if s.starts_with("ok ") => "No health warnings",
        Some(s) if s.starts_with("watch ") && !s.contains("no recent SMART sample") => {
            "Review the health report"
        }
        _ => "No recent health reading",
    }
}

pub fn overview(live: &Live) -> (bool, String, String) {
    let total = live.rows.len();
    let missing = live.rows.iter().filter(|d| d.spin == Spin::Missing).count();
    let unknown = live.rows.iter().filter(|d| d.spin == Spin::Unknown).count();
    let sleeping = live.rows.iter().filter(|d| d.spin == Spin::Standby).count();
    let urgent = live.smart.values().any(|s| s.starts_with("act "));
    let caution = live
        .smart
        .values()
        .any(|s| s.starts_with("watch ") && !s.contains("no recent SMART sample"));
    let (title, body) = if urgent {
        (
            "A drive needs your attention".into(),
            "Back up important files and review the drive’s health report.".into(),
        )
    } else if missing > 0 {
        (
            format!("{} disconnected", quantity(missing as u64, "drive")),
            "Check the power and cables, then refresh the drive list.".into(),
        )
    } else if caution {
        (
            "Review your drive health".into(),
            "A drive has reported a change worth checking.".into(),
        )
    } else if unknown > 0 {
        (
            "Some readings are unavailable".into(),
            "Check that your account can read the drive information.".into(),
        )
    } else if live.activity == "Merged view is unmounted." {
        (
            "Your library folder is offline".into(),
            "Your drives are connected. Preview the steps to make the folder available.".into(),
        )
    } else if total == 0
        || live.rows.iter().any(|d| {
            !live
                .smart
                .get(&d.serial)
                .is_some_and(|s| s.starts_with("ok "))
        })
    {
        (
            "Drive health is unconfirmed".into(),
            "Check your awake drives for a recent health reading.".into(),
        )
    } else {
        return (
            true,
            "Everything looks good".into(),
            format!(
                "{} connected. {} awake and {sleeping} asleep.",
                quantity(total as u64, "drive"),
                total - sleeping
            ),
        );
    };
    (false, title, body)
}

#[derive(Default)]
pub struct Message {
    pub title: String,
    pub body: String,
    pub details: String,
}
impl Message {
    pub fn new(title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            details: String::new(),
        }
    }
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = details.into();
        self
    }
    pub fn error(task: &str, error: String) -> Self {
        let lower = error.to_lowercase();
        let hint = if lower.contains("permission denied")
            || lower.contains("operation not permitted")
            || lower.contains("read-only")
        {
            "Your account doesn’t have access. Check the file or drive permissions."
        } else if lower.contains("drive disconnected") || lower.contains("disk is missing") {
            "This drive is disconnected. Check its cables, then refresh My drives."
        } else if lower.contains("changed") {
            "Something changed since the last check. Reload your settings or preview the changes again."
        } else if lower.contains("no available cataloged") {
            "Check the show title and connect its drive. You may also need to update the show list."
        } else if lower.contains("run scan") || lower.contains("no such table") {
            "Connect your drives and update the show list in My shows."
        } else if lower.contains("no such file") {
            "Check that the file or folder still exists and the drive is connected."
        } else if lower.contains("overlapping") || lower.contains("mount path") {
            "Use separate folders with full paths starting with /. Keep the library outside the drive folders."
        } else if lower.contains("duplicate") || lower.contains("serial") {
            "Use a different name and serial number for each drive."
        } else {
            "Review the details below and try again. Your drives may need to be reconnected."
        };
        Self::new(task, hint).with_details(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_ranges_across_seasons_do_not_count_specials() {
        let data = serde_json::json!({
            "missing": [
                {"season": 2, "ranges": [{"first":3,"last":3},{"first":7,"last":8}]},
                {"season": 3, "ranges": [{"first":1,"last":2}]}
            ],
            "specials": [{}]
        });
        let finding = Finding::summarize("Test".into(), &data, String::new());
        assert_eq!(finding.missing, 5);
        assert_eq!(finding.season, Some(2));
        assert!(finding.description.contains("7–8"));
    }

    #[test]
    fn overview_needs_a_good_reading_and_prioritizes_backup_warnings() {
        let mut live = Live {
            rows: vec![hddctl::dashboard::DiskRow {
                name: "Shows".into(),
                serial: "TEST".into(),
                spin: Spin::Standby,
                temperature: None,
                free: None,
                cached: false,
                cold: false,
            }],
            smart: Default::default(),
            heat: Default::default(),
            activity: "No recent reads.".into(),
            at: std::time::Instant::now(),
        };
        assert!(!overview(&live).0);
        live.smart.insert("TEST".into(), "ok · 10 min ago".into());
        let (ok, _, details) = overview(&live);
        assert!(ok && details.contains("1 asleep"));
        live.rows[0].spin = Spin::Missing;
        assert!(overview(&live).1.contains("disconnected"));
        live.smart
            .insert("TEST".into(), "act · pending sectors".into());
        assert!(overview(&live).2.contains("Back up"));
    }

    #[test]
    fn raw_error_stays_in_details() {
        let error = Message::error(
            "Couldn’t open this drive",
            "/dev/sda: Permission denied".into(),
        );
        assert!(!error.body.contains("/dev/"));
        assert!(error.body.contains("access"));
        assert!(error.details.contains("/dev/"));
    }
}
