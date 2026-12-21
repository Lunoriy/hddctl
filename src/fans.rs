use crate::catalog::Catalog;
use crate::devices::{Block, Linux, Spin};
use crate::pool::{Pool, matching_disk};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

const TEMPLATE: &str = include_str!("../contrib/fan2go/fan2go.yaml.example");

pub(crate) struct TemperatureCache {
    catalog: Option<Catalog>,
    recent: HashMap<String, i64>,
}

pub(crate) struct Temperature {
    pub spin: Spin,
    pub millidegrees: Option<i64>,
}

impl Temperature {
    pub(crate) fn awake(&self) -> Option<i64> {
        self.millidegrees.filter(|_| self.spin == Spin::Active)
    }

    fn write(&self, name: &str, mut output: impl Write) -> Result<()> {
        let value = self
            .millidegrees
            .map_or("unavailable".into(), |value| format!("{value} m°C"));
        let state = match self.spin {
            Spin::Standby => " [sleeping]",
            Spin::Unknown => " [power state unknown]",
            Spin::Missing => " [disk missing]",
            Spin::Active => "",
        };
        writeln!(output, "{name}  {value}{state}")?;
        Ok(())
    }
}

impl TemperatureCache {
    pub fn new(pool: &Pool) -> Self {
        Self {
            catalog: Catalog::open_write(&pool.catalog)
                .or_else(|_| Catalog::open_read_only(&pool.catalog))
                .ok(),
            recent: HashMap::new(),
        }
    }

    pub fn observe(&mut self, serial: &str, linux: &Linux, disk: Option<&Block>) -> Temperature {
        let (spin, live) = disk.map_or((Spin::Missing, None), |disk| linux.telemetry(disk));
        if let Some(value) = live
            && self.recent.get(serial) != Some(&value)
        {
            self.recent.insert(serial.to_owned(), value);
            if let Some(catalog) = &self.catalog {
                let _ = catalog.save_temperature(serial, value);
            }
        }
        let millidegrees = if spin == Spin::Standby {
            self.recent.get(serial).copied().or_else(|| {
                self.catalog
                    .as_ref()?
                    .cached_temperature(serial)
                    .ok()
                    .flatten()
            })
        } else {
            live
        };
        Temperature { spin, millidegrees }
    }

    pub fn read(
        &mut self,
        pool: &Pool,
        linux: &Linux,
        disks: &[Block],
    ) -> Result<Vec<Temperature>> {
        pool.drives
            .iter()
            .map(|drive| Ok(self.observe(&drive.serial, linux, matching_disk(drive, disks)?)))
            .collect()
    }
}

pub fn show(
    pool: &Pool,
    hottest: bool,
    mut output: impl Write,
    mut diagnostics: impl Write,
) -> Result<()> {
    let linux = Linux::default();
    let rows = TemperatureCache::new(pool).read(pool, &linux, &linux.passive_disks()?)?;
    for (drive, row) in pool.drives.iter().zip(&rows) {
        if !hottest {
            row.write(&drive.name, &mut output)?;
        } else if row.spin == Spin::Standby {
            row.write(&drive.name, &mut diagnostics)?;
        }
    }
    if hottest {
        if let Some(value) = rows.iter().filter_map(Temperature::awake).max() {
            writeln!(output, "{value}")?;
        } else {
            writeln!(diagnostics, "No reading from an awake drivetemp sensor.")?;
        }
    }
    Ok(())
}

pub fn hottest(pool: &Pool) -> Result<Option<i64>> {
    let linux = Linux::default();
    Ok(TemperatureCache::new(pool)
        .read(pool, &linux, &linux.passive_disks()?)?
        .iter()
        .filter_map(Temperature::awake)
        .max())
}

pub fn write_stub(output: &Path, pool_config: &Path) -> Result<()> {
    let executable = std::env::current_exe()?;
    let pool_config = std::path::absolute(pool_config)?;
    let content = TEMPLATE
        .replace("@HDDCTL@", &yaml_path(&executable)?)
        .replace("@POOL_CONFIG@", &yaml_path(&pool_config)?);
    if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .with_context(|| format!("create {}", output.display()))?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

fn yaml_path(path: &Path) -> Result<String> {
    // JSON string literals also work as quoted YAML scalars.
    Ok(serde_json::to_string(
        path.to_str().context("fan2go paths must be UTF-8")?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_a_command_sensor_and_leaves_hardware_binding_for_the_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fan2go.yaml");
        let config = dir.path().join("pool with spaces.toml");
        write_stub(&path, &config)?;
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("\"temp\", \"--hottest\""));
        assert!(text.contains(&yaml_path(&config)?));
        assert!(text.contains("sensor: hottest_drive"));
        assert!(text.contains("onSensorFailure: max"));
        assert!(write_stub(&path, &config).is_err());
        assert_eq!(text, fs::read_to_string(&path)?);
        Ok(())
    }
}
