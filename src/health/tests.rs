use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const DAY: i64 = 86_400;
const SMART: &str = r#"{
  "temperature": {"current": 34}, "power_on_time": {"hours": 7000},
  "ata_smart_attributes": {"table": [
    {"id": 4, "value": 97, "raw": {"value": 163}},
    {"id": 5, "value": 100, "raw": {"value": 0}},
    {"id": 193, "value": 90, "raw": {"value": 12844}},
    {"id": 199, "value": 200, "raw": {"value": 1}}
  ]}
}"#;

#[test]
fn samples_ata_attributes_and_respects_the_standby_exit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let smartctl = temp.path().join("smartctl");
    fs::write(
        &smartctl,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
printf '%s\n' "$*" >> args
cat report
exit "$(cat status)"
"#,
    )?;
    fs::set_permissions(&smartctl, fs::Permissions::from_mode(0o755))?;
    fs::write(temp.path().join("report"), SMART)?;
    // A health flag in the exit status can accompany valid SMART statistics.
    fs::write(temp.path().join("status"), "8")?;
    let block = Block {
        path: "/dev/sda".into(),
        kind: "disk".into(),
        serial: Some("SERIAL-A".into()),
        uuid: None,
        label: None,
        number: "8:0".into(),
        ro: false,
        children: vec![],
    };
    let sample = read_smart(smartctl.as_os_str(), &block, 100)?.unwrap();
    assert_eq!(
        (
            sample.temperature,
            sample.power_on_hours,
            sample.start_stop,
            sample.load_cycles
        ),
        (Some(34), Some(7000), Some(163), Some(12844))
    );
    assert_eq!(
        sample.attributes[&199],
        SmartAttribute {
            raw: Some(1),
            normalized: Some(200)
        }
    );
    fs::write(temp.path().join("report"), r#"{"power_mode":"STANDBY"}"#)?;
    fs::write(temp.path().join("status"), "77")?;
    assert!(read_smart(smartctl.as_os_str(), &block, 101)?.is_none());
    assert_eq!(
        fs::read_to_string(temp.path().join("args"))?,
        "-n standby,77 -A -j /dev/sda\n"
        .repeat(2)
    );
    Ok(())
}

fn trend_sample(
    day: i64,
    realloc: u64,
    crc: u64,
    start_stop: u64,
    cycles: u64,
    temp: i64,
) -> SmartSample {
    let attribute = |raw| SmartAttribute {
        raw: Some(raw),
        normalized: Some(100),
    };
    SmartSample {
        at: day * DAY,
        temperature: Some(temp),
        power_on_hours: Some(4000 + (day * 24) as u64),
        start_stop: Some(start_stop),
        load_cycles: Some(cycles),
        attributes: BTreeMap::from([(5, attribute(realloc)), (199, attribute(crc))]),
    }
}

#[test]
fn stored_histories_distinguish_ok_watch_and_act_and_claim_alert_transitions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let catalog = Catalog::open_write(&dir.path().join("catalog"))?;
    for sample in [
        trend_sample(1, 400, 55, 1000, 20000, 34),
        trend_sample(4, 400, 55, 1001, 20002, 35),
        trend_sample(11, 400, 55, 1001, 20002, 33),
        trend_sample(14, 400, 55, 1002, 20020, 34),
    ] {
        catalog.save_smart("A", &sample)?;
    }
    let read =
        |day| -> Result<Assessment> { Ok(assess(&catalog.smart_history("A", 0, day * DAY)?)) };
    assert_eq!(read(14)?.state, State::Ok);
    assert!(!catalog.claim_health_alert("A", State::Ok as u8, 14 * DAY)?);

    catalog.save_smart("A", &trend_sample(15, 401, 57, 1004, 20023, 38))?;
    let watch = read(15)?;
    assert_eq!(watch.state, State::Watch);
    assert!(
        watch
            .reasons
            .iter()
            .any(|reason| reason.starts_with("reallocated sectors rose by 1"))
    );
    assert!(!catalog.claim_health_alert("A", State::Watch as u8, 15 * DAY)?);

    catalog.save_smart("A", &trend_sample(16, 405, 63, 1300, 23700, 45))?;
    catalog.save_smart("A", &trend_sample(17, 408, 65, 1500, 24000, 46))?;
    let act = read(17)?;
    assert_eq!(act.state, State::Act);
    for expected in ["CRC errors", "load-cycle", "start-stop", "temperature"] {
        assert!(
            act.reasons.iter().any(|reason| reason.contains(expected)),
            "{expected}: {:?}",
            act.reasons
        );
    }
    assert!(catalog.claim_health_alert("A", State::Act as u8, 17 * DAY)?);
    assert!(!catalog.claim_health_alert("A", State::Act as u8, 17 * DAY + 1)?);
    catalog.sent_health_alert("A", 17 * DAY)?;
    assert!(!catalog.claim_health_alert("A", State::Act as u8, 18 * DAY)?);
    assert!(!catalog.claim_health_alert("A", State::Watch as u8, 19 * DAY)?);
    assert!(catalog.claim_health_alert("A", State::Act as u8, 20 * DAY)?);
    Ok(())
}

#[test]
fn counter_resets_are_not_spikes_and_a_single_hot_sample_is_not_a_drift() {
    let samples = [
        trend_sample(1, 80, 60, 10000, 99999, 35),
        trend_sample(2, 80, 60, 10000, 99999, 35),
        trend_sample(10, 2, 0, 0, 0, 35),
        trend_sample(11, 2, 0, 0, 0, 36),
        trend_sample(12, 2, 0, 0, 0, 52),
    ];
    assert_eq!(assess(&samples).state, State::Ok);
}

#[test]
fn sends_one_ntfy_message_when_health_enters_act() -> Result<()> {
    let (topic, request) = ntfy::fake_server(200);
    let mut pool: Pool = toml::from_str(
        r#"
        merged = "/pool"
        [[drives]]
        name = "d3"
        serial = "DEVICE-A"
        mount = "/disk"
    "#,
    )?;
    pool.ntfy_topic = Some(topic);
    let temp = tempfile::tempdir()?;
    let catalog = Catalog::open_write(&temp.path().join("catalog"))?;
    let drive = &pool.drives[0];
    let assessment = Assessment {
        state: State::Act,
        reasons: vec!["reallocated sectors rose by 9".into()],
    };
    notify(&pool, drive, &catalog, &assessment, 1)?;
    let message = request.join().unwrap();
    assert!(message.contains("d3 [DEVICE-A]") && message.contains("reallocated sectors rose by 9"));
    // No listener remains. A duplicate alert would fail or leave a retry claim.
    notify(&pool, drive, &catalog, &assessment, 1000)?;
    assert!(!catalog.claim_health_alert(&drive.serial, State::Act as u8, 2000)?);
    Ok(())
}
