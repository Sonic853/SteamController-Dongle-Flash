use crate::protocol::Transport;
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hidapi::{HidApi, HidDevice};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
};

pub const VID: u16 = 0x28de;
pub const MODE_WARNING:&str="Entering bootloader may erase page 0 and program LJMP 7800. A later dump is not a pre-switch original backup. Power cycling may NOT restore the original application. No automatic recovery.";
pub fn boot(pid: u16) -> bool {
    matches!(pid, 0x1042 | 0x1043)
}
fn supported(pid: u16) -> bool {
    matches!(pid, 0x1042 | 0x1043 | 0x1142 | 0x2100..=0x2102)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Info {
    #[serde(skip)]
    pub raw_path: Vec<u8>,
    pub path: String,
    pub path_b64: String,
    #[serde(serialize_with = "hex_id")]
    pub vid: u16,
    #[serde(serialize_with = "hex_id")]
    pub pid: u16,
    pub mode: &'static str,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
    pub interface_number: i32,
    pub usage_page: u16,
    pub usage: u16,
}
fn hex_id<S: serde::Serializer>(
    value: &u16,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("{value:04x}"))
}
pub fn enumerate(api: &mut HidApi) -> Result<Vec<Info>> {
    api.refresh_devices()?;
    Ok(api
        .device_list()
        .filter(|d| d.vendor_id() == VID && supported(d.product_id()))
        .map(|d| {
            let raw = d.path().to_bytes().to_vec();
            Info {
                path: String::from_utf8_lossy(&raw).to_string(),
                path_b64: STANDARD.encode(&raw),
                raw_path: raw,
                vid: d.vendor_id(),
                pid: d.product_id(),
                mode: if boot(d.product_id()) {
                    "bootloader"
                } else {
                    "runtime"
                },
                serial: d.serial_number().map(str::to_owned),
                product: d.product_string().map(str::to_owned),
                manufacturer: d.manufacturer_string().map(str::to_owned),
                interface_number: d.interface_number(),
                usage_page: d.usage_page(),
                usage: d.usage(),
            }
        })
        .collect())
}
pub fn decode_path(token: &str) -> Result<Vec<u8>> {
    let path = STANDARD
        .decode(token)
        .context("Invalid path_b64; copy the full token from list")?;
    ensure!(
        !path.is_empty() && !path.contains(&0),
        "Empty/NUL-containing device path"
    );
    Ok(path)
}
pub fn select(devices: &[Info], token: &str, want_boot: bool) -> Result<Info> {
    let path = decode_path(token)?;
    let found: Vec<_> = devices.iter().filter(|d| d.raw_path == path).collect();
    ensure!(
        found.len() == 1,
        "Device path absent or ambiguous; list again after re-enumeration"
    );
    let info = found[0];
    ensure!(info.vid == VID, "Not Valve VID");
    if want_boot {
        ensure!(
            boot(info.pid),
            "Requires an already selected bootloader 28DE:1042/1043; never auto-enter"
        );
        ensure!(
            matches!(info.interface_number, -1 | 0),
            "Requires bootloader interface 0 or unknown"
        );
    } else {
        ensure!(
            matches!(info.pid, 0x1142 | 0x2100..=0x2102),
            "Requires supported runtime PID"
        );
        if info.pid == 0x1142 {
            ensure!(
                info.interface_number == 1 || info.path.to_ascii_lowercase().contains("mi_01"),
                "SC runtime requires interface 1 / mi_01"
            );
        }
    }
    Ok(info.clone())
}

/// Determine the maximum API Feature frame length from HID short items.
/// Reject unsupported/truncated descriptors instead of allowing backend truncation.
pub fn feature_frame_length(desc: &[u8]) -> Result<usize> {
    let (mut pos, mut size, mut count, mut id) = (0usize, 0usize, 0usize, 0u8);
    let mut stack = Vec::new();
    let mut bits: BTreeMap<u8, usize> = BTreeMap::new();
    while pos < desc.len() {
        let tag = desc[pos];
        pos += 1;
        ensure!(tag != 0xfe, "Long descriptor items unsupported");
        let len = match tag & 3 {
            3 => 4,
            n => n as usize,
        };
        ensure!(pos + len <= desc.len(), "Truncated HID descriptor");
        let mut value = 0usize;
        for (i, b) in desc[pos..pos + len].iter().enumerate() {
            value |= (*b as usize) << (i * 8);
        }
        pos += len;
        match tag & 0xfc {
            0x74 => size = value,
            0x94 => count = value,
            0x84 => {
                ensure!((1..=255).contains(&value), "Invalid report ID");
                id = value as u8;
            }
            0xa4 => stack.push((size, count, id)),
            0xb4 => {
                (size, count, id) = stack.pop().context("Invalid HID global POP")?;
            }
            0xb0 => {
                let n = size.checked_mul(count).context("HID size overflow")?;
                let total = bits.entry(id).or_default();
                *total = total.checked_add(n).context("HID size overflow")?;
                ensure!(*total <= 8 * 65535, "Unreasonable Feature size");
            }
            _ => {}
        }
    }
    ensure!(stack.is_empty(), "Unbalanced HID global PUSH");
    bits.values()
        .map(|n| n.div_ceil(8) + 1)
        .max()
        .context("No Feature report in descriptor")
}

pub struct NativeIo {
    device: HidDevice,
}
impl NativeIo {
    pub fn open(api: &HidApi, info: &Info, frame_length: usize) -> Result<Self> {
        let path = CString::new(info.raw_path.clone())?;
        let device = api
            .open_path(&path)
            .context("Open exact selected HID path")?;
        let actual = device.get_device_info()?;
        ensure!(
            actual.vendor_id() == info.vid
                && actual.product_id() == info.pid
                && actual.path().to_bytes() == info.raw_path,
            "Opened device identity changed; no report sent"
        );
        let mut desc = vec![0; 16384];
        let n = device.get_report_descriptor(&mut desc)?;
        ensure!(
            n < desc.len(),
            "Possibly truncated descriptor; refusing device"
        );
        let reported = feature_frame_length(&desc[..n])?;
        ensure!(reported==frame_length,"Feature frame size {reported}, expected {frame_length}; refusing backend padding/truncation");
        Ok(Self { device })
    }
}
impl Transport for NativeIo {
    fn send_feature(&mut self, frame: &[u8]) -> Result<()> {
        self.device.send_feature_report(frame)?;
        Ok(())
    }
    fn get_feature(&mut self) -> Result<Vec<u8>> {
        let mut data = vec![0; 65];
        let n = self.device.get_feature_report(&mut data)?;
        ensure!(
            n <= data.len(),
            "Backend reported oversized Feature response {n}"
        );
        data.truncate(n);
        Ok(data)
    }
    fn read_input(&mut self, timeout_ms: i32) -> Result<Vec<u8>> {
        let mut data = vec![0; 64];
        let n = self.device.read_timeout(&mut data, timeout_ms)?;
        ensure!(n <= data.len(), "Oversized input response");
        data.truncate(n);
        Ok(data)
    }
}

pub type Snapshot = BTreeMap<Vec<u8>, Info>;
pub fn snapshot(devices: &[Info]) -> Result<Snapshot> {
    let mut result = BTreeMap::new();
    for d in devices {
        ensure!(
            result.insert(d.raw_path.clone(), d.clone()).is_none(),
            "Duplicate HID paths"
        );
    }
    Ok(result)
}
pub fn candidate(
    baseline: &Snapshot,
    current: &Snapshot,
    runtime: &[u8],
    expected: u16,
    seen: &mut BTreeSet<Vec<u8>>,
) -> Result<Option<Info>> {
    for (path, info) in baseline {
        if path == runtime && !current.contains_key(path) {
            continue;
        }
        ensure!(
            current.get(path) == Some(info),
            "Other HID path/metadata changed; no automatic association or reset retry"
        );
    }
    let mut new = Vec::new();
    for (path, info) in current.iter().filter(|(p, _)| !baseline.contains_key(*p)) {
        if boot(info.pid) && info.pid != expected {
            bail!("Unexpected bootloader PID {:04x}; stock expected {:04x} is NOT invariant. Mixed firmware possible; list and verify manually.",info.pid,expected);
        }
        ensure!(
            info.vid == VID && info.pid == expected && matches!(info.interface_number, -1 | 0),
            "Unexpected new PID/interface; no association"
        );
        seen.insert(path.clone());
        new.push(info);
    }
    ensure!(
        seen.len() <= 1,
        "Multiple new candidates, refusing automatic selection"
    );
    if !current.contains_key(runtime) && new.len() == 1 {
        Ok(Some(new[0].clone()))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn info(path: &str, pid: u16) -> Info {
        Info {
            raw_path: path.as_bytes().to_vec(),
            path: path.into(),
            path_b64: STANDARD.encode(path),
            vid: VID,
            pid,
            mode: if boot(pid) { "bootloader" } else { "runtime" },
            serial: None,
            product: None,
            manufacturer: None,
            interface_number: 0,
            usage_page: 0,
            usage: 0,
        }
    }
    #[test]
    fn tokens_and_selection() {
        let d = info("boot", 0x1043);
        assert_eq!(
            select(std::slice::from_ref(&d), &d.path_b64, true).unwrap(),
            d
        );
        for s in ["", "!", "AA=="] {
            assert!(decode_path(s).is_err());
        }
        assert!(select(
            &[info("runtime", 0x2101)],
            &STANDARD.encode("runtime"),
            true
        )
        .is_err());
        assert!(select(&[info("sc", 0x1142)], &STANDARD.encode("sc"), false).is_err());
    }
    #[test]
    fn feature_sizes() {
        assert_eq!(
            feature_frame_length(&[0x75, 8, 0x95, 64, 0xb1, 2]).unwrap(),
            65
        );
        assert_eq!(
            feature_frame_length(&[0x85, 255, 0x75, 8, 0x95, 63, 0xb1, 2]).unwrap(),
            64
        );
        assert!(feature_frame_length(&[0x75]).is_err());
        assert!(feature_frame_length(&[0xfe]).is_err());
        assert!(feature_frame_length(&[]).is_err());
        assert!(feature_frame_length(&[0xb4]).is_err());
    }
    #[test]
    fn feature_push_pop_and_accumulation() {
        assert_eq!(
            feature_frame_length(&[
                0x75, 8, 0x95, 32, 0xb1, 2, 0xa4, 0x95, 16, 0xb1, 2, 0xb4, 0xb1, 2
            ])
            .unwrap(),
            81
        );
    }
    #[test]
    fn unique_new_candidate_only() {
        let r = info("runtime", 0x2101);
        let old = info("old", 0x1043);
        let new = info("new", 0x1043);
        let base = snapshot(&[r.clone(), old.clone()]).unwrap();
        let mut seen = BTreeSet::new();
        assert!(candidate(
            &base,
            &snapshot(&[r.clone(), old.clone(), new.clone()]).unwrap(),
            &r.raw_path,
            0x1043,
            &mut seen
        )
        .unwrap()
        .is_none());
        assert_eq!(
            candidate(
                &base,
                &snapshot(&[old, new.clone()]).unwrap(),
                &r.raw_path,
                0x1043,
                &mut seen
            )
            .unwrap(),
            Some(new)
        );
    }
    #[test]
    fn reject_old_multiple_mixed_and_other_changes() {
        let r = info("r", 0x1142);
        let old = info("old", 0x1042);
        let base = snapshot(&[r.clone(), old.clone()]).unwrap();
        assert!(candidate(
            &base,
            &snapshot(std::slice::from_ref(&old)).unwrap(),
            &r.raw_path,
            0x1042,
            &mut BTreeSet::new()
        )
        .unwrap()
        .is_none());
        assert!(candidate(
            &base,
            &snapshot(&[old.clone(), info("a", 0x1042), info("b", 0x1042)]).unwrap(),
            &r.raw_path,
            0x1042,
            &mut BTreeSet::new()
        )
        .is_err());
        assert!(candidate(
            &base,
            &snapshot(&[old, info("mixed", 0x1043)]).unwrap(),
            &r.raw_path,
            0x1042,
            &mut BTreeSet::new()
        )
        .is_err());
        assert!(candidate(
            &base,
            &snapshot(&[]).unwrap(),
            &r.raw_path,
            0x1042,
            &mut BTreeSet::new()
        )
        .is_err());
    }
}
