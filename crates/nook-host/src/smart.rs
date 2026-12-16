//! Disk health from smartctl. Reading SMART can take seconds a disk, so it's
//! read in the background and scrapes report the latest readings.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nook_disks::Disk;
use nook_zfs::{Runner, SystemRunner};
use serde_json::Value;

/// The ATA attributes whose raw counts most often come before a failure.
pub const ATA_ATTRIBUTES: &[u8] = &[5, 187, 188, 197, 198, 199];

const TIMEOUT: Duration = Duration::from_secs(30);
/// smartctl's exit status when `-n standby` finds the disk spun down.
const ASLEEP: i32 = 250;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    /// The disk's own overall assessment.
    pub passed: Option<bool>,
    pub temperature_celsius: Option<i64>,
    pub power_on_hours: Option<u64>,
    /// Raw values of [`ATA_ATTRIBUTES`] the disk reports, by id, with names.
    pub ata: BTreeMap<u8, (String, u64)>,
    pub nvme: Option<Nvme>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Nvme {
    pub critical_warning: u64,
    /// Percent of spare capacity left.
    pub available_spare: u64,
    /// Percent of rated endurance used; can exceed 100.
    pub percentage_used: u64,
    pub media_errors: u64,
}

/// Parse `smartctl --json -a` output.
/// What the API shows of a reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Health {
    pub passed: Option<bool>,
    pub temperature_celsius: Option<i64>,
    pub power_on_hours: Option<u64>,
    pub reallocated_sectors: u64,
    pub unreadable_sectors: u64,
    /// NVMe critical warning bits and media errors.
    pub nvme: Option<(u64, u64)>,
}

impl From<&Reading> for Health {
    fn from(r: &Reading) -> Self {
        let raw = |id| r.ata.get(&id).map_or(0, |(_, v)| *v);
        Health {
            passed: r.passed,
            temperature_celsius: r.temperature_celsius,
            power_on_hours: r.power_on_hours,
            reallocated_sectors: raw(5),
            unreadable_sectors: raw(197) + raw(198),
            nvme: r
                .nvme
                .as_ref()
                .map(|n| (n.critical_warning, n.media_errors)),
        }
    }
}

pub fn parse(out: &str) -> Result<Reading, String> {
    let v: Value = serde_json::from_str(out).map_err(|e| e.to_string())?;
    let u = |p: &str| v.pointer(p).and_then(Value::as_u64);
    let mut r = Reading {
        passed: v.pointer("/smart_status/passed").and_then(Value::as_bool),
        temperature_celsius: v.pointer("/temperature/current").and_then(Value::as_i64),
        power_on_hours: u("/power_on_time/hours"),
        ..Reading::default()
    };
    if let Some(table) = v
        .pointer("/ata_smart_attributes/table")
        .and_then(Value::as_array)
    {
        for a in table {
            let id = a
                .get("id")
                .and_then(Value::as_u64)
                .and_then(|i| u8::try_from(i).ok());
            let raw = a.pointer("/raw/value").and_then(Value::as_u64);
            if let (Some(id), Some(raw)) = (id, raw)
                && ATA_ATTRIBUTES.contains(&id)
            {
                let name = a.get("name").and_then(Value::as_str).unwrap_or_default();
                r.ata.insert(id, (name.to_string(), raw));
            }
        }
    }
    if v.get("nvme_smart_health_information_log").is_some() {
        let n = |k: &str| u(&format!("/nvme_smart_health_information_log/{k}")).unwrap_or(0);
        r.nvme = Some(Nvme {
            critical_warning: n("critical_warning"),
            available_spare: n("available_spare"),
            percentage_used: n("percentage_used"),
            media_errors: n("media_errors"),
        });
    }
    if r == Reading::default() {
        return Err("no SMART data".into());
    }
    Ok(r)
}

/// smartctl's messages, for an error.
fn messages(out: &str) -> String {
    let v: Value = serde_json::from_str(out).unwrap_or_default();
    let msgs: Vec<&str> = v
        .pointer("/smartctl/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("string").and_then(Value::as_str))
        .collect();
    if msgs.is_empty() {
        "no output".into()
    } else {
        msgs.join("; ")
    }
}

enum Read {
    Asleep,
    Failed,
    Ok(Reading),
}

/// The latest reading of each disk, refreshed by [`Smart::refresh`].
pub struct Smart {
    runner: Arc<dyn Runner>,
    program: String,
    readings: Mutex<BTreeMap<String, Reading>>,
}

impl Smart {
    pub fn system() -> Self {
        Self::new(Arc::new(SystemRunner), "smartctl")
    }

    pub fn new(runner: Arc<dyn Runner>, program: impl Into<String>) -> Self {
        Self {
            runner,
            program: program.into(),
            readings: Mutex::new(BTreeMap::new()),
        }
    }

    /// Read every disk in `disks`. A disk that is asleep keeps its last
    /// reading; one that can't be read, or is no longer attached, loses it.
    pub fn refresh(&self, disks: &[Disk]) {
        for d in disks {
            match self.read(d) {
                Read::Asleep => {}
                Read::Failed => {
                    self.readings.lock().unwrap().remove(&d.name);
                }
                Read::Ok(r) => {
                    self.readings.lock().unwrap().insert(d.name.clone(), r);
                }
            }
        }
        self.readings
            .lock()
            .unwrap()
            .retain(|name, _| disks.iter().any(|d| &d.name == name));
    }

    fn read(&self, d: &Disk) -> Read {
        let args = [
            "--json".to_string(),
            "-a".to_string(),
            "-n".to_string(),
            format!("standby,{ASLEEP}"),
            d.path.display().to_string(),
        ];
        let out = match self.runner.run(&self.program, &args, TIMEOUT) {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(disk = %d.name, "smart: run {}: {e}", self.program);
                return Read::Failed;
            }
        };
        let code = out.code.unwrap_or(-1);
        if code == ASLEEP {
            return Read::Asleep;
        }
        // Bits 0 and 1: the command line was bad or the device couldn't be
        // opened. The other bits report what the disk said, which is data.
        if code < 0 || code & 0b11 != 0 {
            tracing::debug!(disk = %d.name, code, "smart: {}", messages(&out.stdout));
            return Read::Failed;
        }
        match parse(&out.stdout) {
            Ok(r) => Read::Ok(r),
            Err(e) => {
                tracing::debug!(disk = %d.name, "smart: {e}");
                Read::Failed
            }
        }
    }

    pub fn readings(&self) -> BTreeMap<String, Reading> {
        self.readings.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use nook_zfs::Output;

    use super::*;

    const ATA: &str = r#"{"smartctl":{"exit_status":0},"smart_status":{"passed":true},
      "temperature":{"current":34},"power_on_time":{"hours":12345},
      "ata_smart_attributes":{"revision":16,"table":[
        {"id":1,"name":"Raw_Read_Error_Rate","value":200,"raw":{"value":7,"string":"7"}},
        {"id":5,"name":"Reallocated_Sector_Ct","value":200,"raw":{"value":3,"string":"3"}},
        {"id":197,"name":"Current_Pending_Sector","value":200,"raw":{"value":0,"string":"0"}}]}}"#;

    const NVME: &str = r#"{"smart_status":{"passed":false,"nvme":{"value":4}},
      "temperature":{"current":41},"power_on_time":{"hours":100},
      "nvme_smart_health_information_log":{"critical_warning":4,"temperature":41,
        "available_spare":100,"available_spare_threshold":10,"percentage_used":7,
        "media_errors":0}}"#;

    #[test]
    fn ata_readings_keep_the_attributes_that_predict_failure() {
        let r = parse(ATA).unwrap();
        assert_eq!(r.passed, Some(true));
        assert_eq!(r.temperature_celsius, Some(34));
        assert_eq!(r.power_on_hours, Some(12345));
        assert_eq!(r.ata.len(), 2, "attribute 1 is left out");
        assert_eq!(r.ata[&5], ("Reallocated_Sector_Ct".into(), 3));
        assert_eq!(r.nvme, None);
    }

    #[test]
    fn nvme_readings_carry_the_health_log() {
        let r = parse(NVME).unwrap();
        assert_eq!(r.passed, Some(false));
        let n = r.nvme.unwrap();
        assert_eq!(
            (n.critical_warning, n.available_spare, n.percentage_used),
            (4, 100, 7)
        );
    }

    #[test]
    fn output_without_smart_data_is_an_error() {
        assert!(parse(r#"{"smartctl":{"exit_status":4}}"#).is_err());
        assert!(parse("not json").is_err());
    }

    struct Replies(Mutex<Vec<(i32, &'static str)>>);

    impl Runner for Replies {
        fn run_with(&self, _: &str, _: &[String], _: &[u8], _: Duration) -> io::Result<Output> {
            let (code, stdout) = self.0.lock().unwrap().remove(0);
            Ok(Output {
                code: Some(code),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }

    fn disk(name: &str) -> Disk {
        Disk {
            name: name.into(),
            path: PathBuf::from(format!("/dev/{name}")),
            by_id: None,
            wwn: None,
            serial: None,
            model: None,
            size_bytes: 0,
            rotational: None,
            removable: false,
        }
    }

    #[test]
    fn asleep_disks_keep_their_last_reading_and_gone_ones_are_dropped() {
        let failing_bit = 0b1000;
        let smart = Smart::new(
            Arc::new(Replies(Mutex::new(vec![
                (0, ATA),
                (failing_bit, NVME),
                (ASLEEP, ""),
                (2, r#"{"smartctl":{"messages":[{"string":"open failed"}]}}"#),
            ]))),
            "smartctl",
        );
        smart.refresh(&[disk("sda"), disk("nvme0n1")]);
        assert_eq!(smart.readings().len(), 2, "a failing disk is still read");
        smart.refresh(&[disk("sda")]);
        assert_eq!(
            smart.readings()["sda"].temperature_celsius,
            Some(34),
            "asleep"
        );
        assert!(!smart.readings().contains_key("nvme0n1"), "detached");
        smart.refresh(&[disk("sda")]);
        assert!(
            !smart.readings().contains_key("sda"),
            "an open failure drops it"
        );
    }
}
