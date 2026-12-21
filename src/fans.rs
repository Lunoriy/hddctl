use crate::devices::Linux;
use crate::pool::Pool;
use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

const TEMPLATE: &str = include_str!("../contrib/fan2go/fan2go.yaml.example");

pub fn hottest(pool: &Pool) -> Result<Option<i64>> {
    let linux = Linux::default();
    linux.hottest(pool, &linux.disks()?)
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
