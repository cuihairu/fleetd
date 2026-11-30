//! Android device capability profile (RES-CAPS-001, 2026-11-30): pure
//! classification + `detail` JSON shapes. The adb probe collects raw
//! `getprop` strings, this module decides emulator-vs-real and builds the
//! profile stored in the resources row. Kept framework-free and unit-tested
//! so the classification can be verified without a device attached.

use serde::{Deserialize, Serialize};

/// Raw properties collected from one `adb -s <id> shell getprop …` batch.
/// Every field is optional: an offline/partially answering device keeps
/// whatever it last reported (the probe merges with the old profile).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceProps {
    pub serialno: Option<String>,
    pub qemu: Option<String>,
    pub hardware: Option<String>,
    pub platform: Option<String>,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub abi: Option<String>,
    pub abilist: Option<String>,
    pub android: Option<String>,
}

/// Structured profile written to `resources.detail` JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub serial: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub model: String,
    pub vendor: String,
    pub hardware: String,
    pub abi: String,
    pub android: String,
    // extra facts beyond the spec's minimum — `platform` and the full ABI
    // list matter when routing a test to a specific CPU arch
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub abilist: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    // RES-DISCOVER-001 1a3: top third-party packages, honest absence when
    // `pm list packages` fails or is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<String>,
}

/// Emulator rule from the spec: qemu==1 OR hardware in the known emulator
/// set. Case-insensitive, whitespace tolerant. Anything else is a real
/// device — an unknown hardware word must not silently become "emulator"
/// (that would route real-device-only tests onto a VM).
pub fn is_emulator(props: &DeviceProps) -> bool {
    let qemu = props.qemu.as_deref().unwrap_or("").trim();
    if qemu == "1" || qemu.eq_ignore_ascii_case("true") {
        return true;
    }
    let hw = props.hardware.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    matches!(hw.as_str(), "goldfish" | "ranchu" | "vbox" | "emulator" | "qemu")
}

/// Capability tags for one profile: the generic android tag plus the
/// emulator/real discriminator. Extra ABI tag (`android-x86_64`,
/// `android-arm64`) makes arch-specific routing possible.
pub fn device_caps(profile: &DeviceProfile) -> Vec<String> {
    let mut caps = vec![
        "android".to_string(),
        if profile.kind == "real" {
            "android-real".to_string()
        } else {
            "android-emu".to_string()
        },
    ];
    let abi = profile.abi.trim().to_ascii_lowercase();
    let arch = if abi.starts_with("arm64") {
        Some("arm64")
    } else if abi.contains("arm") {
        Some("arm")
    } else if abi.contains("x86_64") || abi == "x64" {
        Some("x86_64")
    } else if abi.contains("x86") || abi == "x64" {
        Some("x86")
    } else {
        None
    };
    if let Some(a) = arch {
        caps.push(format!("android-{a}"));
    }
    caps
}

/// App-marker caps from installed package ids (RES-DISCOVER-001 1a3):
/// known package fragments map to app:* tags so a task can
/// `requires app:wechat` against a phone. Unknown ids yield nothing.
pub fn app_caps_from_packages(packages: &[String]) -> Vec<String> {
    const MARKERS: &[(&str, &str)] = &[
        ("com.tencent.mm", "app:wechat"),
        ("com.tencent.wework", "app:wecom"),
        ("com.alibaba.android.rimet", "app:dingtalk"),
        ("chrome", "app:chrome"),
        ("com.microsoft.emmx", "app:edge"),
        ("org.mozilla.firefox", "app:firefox"),
        ("cn.wps.moffice", "app:wps"),
        ("com.microsoft.office", "app:office"),
        ("vlc", "app:vlc"),
    ];
    let mut caps = Vec::new();
    for pkg in packages {
        let low = pkg.to_ascii_lowercase();
        for (frag, cap) in MARKERS {
            if low.contains(frag) && !caps.iter().any(|c: &String| c == cap) {
                caps.push((*cap).to_string());
            }
        }
    }
    caps.sort();
    caps.dedup();
    caps
}

/// Build a fresh profile from collected props. Unavailable fields become
/// empty strings (the JSON shape stays stable for every device).
pub fn profile_from(props: &DeviceProps, fallback_serial: &str) -> DeviceProfile {
    DeviceProfile {
        serial: props
            .serialno
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_serial)
            .to_string(),
        kind: if is_emulator(props) { "emulator" } else { "real" }.to_string(),
        model: props.model.as_deref().unwrap_or("").trim().to_string(),
        vendor: props.vendor.as_deref().unwrap_or("").trim().to_string(),
        hardware: props.hardware.as_deref().unwrap_or("").trim().to_string(),
        abi: props.abi.as_deref().unwrap_or("").trim().to_string(),
        android: props.android.as_deref().unwrap_or("").trim().to_string(),
        platform: props.platform.as_deref().unwrap_or("").trim().to_string(),
        abilist: props.abilist.as_deref().unwrap_or("").trim().to_string(),
        status: "online".to_string(),
        apps: Vec::new(),
    }
}

/// Merge a fresh probe into a previous profile: facts the device did not
/// answer this round stay as they were, the status flips to offline and the
/// old profile's other fields are preserved (spec: "offline devices keep
/// their old profile, marked offline").
pub fn merge_offline(previous: &str, fallback_serial: &str) -> Option<DeviceProfile> {
    let mut p: DeviceProfile = serde_json::from_str(previous).ok()?;
    if p.serial.is_empty() {
        p.serial = fallback_serial.to_string();
    }
    p.status = "offline".to_string();
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qemu_flag_marks_emulator() {
        let p = DeviceProps { qemu: Some("1".into()), hardware: Some("unknown".into()), ..Default::default() };
        assert!(is_emulator(&p));
        assert_eq!(profile_from(&p, "any").kind, "emulator");
    }

    #[test]
    fn ranchu_and_goldfish_are_emulators() {
        for hw in ["ranchu", "goldfish", "vbox", "emulator", "QEMU", " Ranchu "] {
            let p = DeviceProps { hardware: Some(hw.into()), ..Default::default() };
            assert!(is_emulator(&p), "hardware `{hw}` must classify as emulator");
        }
    }

    #[test]
    fn real_device_abi_does_not_imply_emulator() {
        let p = DeviceProps {
            qemu: Some("0".into()),
            hardware: Some("qcom".into()),
            abi: Some("arm64-v8a".into()),
            ..Default::default()
        };
        assert!(!is_emulator(&p));
        let prof = profile_from(&p, "any");
        assert_eq!(prof.kind, "real");
        assert!(device_caps(&prof).contains(&"android-real".to_string()));
        assert!(device_caps(&prof).contains(&"android-arm64".to_string()));
    }

    #[test]
    fn real_vendor_serial_is_kept_not_device_id() {
        let p = DeviceProps {
            serialno: Some("  ABCDEF123456  ".into()),
            qemu: Some("0".into()),
            ..Default::default()
        };
        assert_eq!(profile_from(&p, "emulator-5556").serial, "ABCDEF123456");
    }

    #[test]
    fn missing_serial_falls_back_to_adb_id() {
        let p = DeviceProps { qemu: Some("1".into()), ..Default::default() };
        assert_eq!(profile_from(&p, "emulator-5556").serial, "emulator-5556");
    }

    #[test]
    fn offline_merge_preserves_the_profile_and_marks_status() {
        let p = DeviceProfile {
            serial: "EMULATOR37X3X10X0".into(), kind: "emulator".into(),
            model: "sdk_gphone64_x86_64".into(), vendor: "Google".into(),
            hardware: "ranchu".into(), abi: "x86_64".into(), android: "13".into(),
            platform: String::new(), abilist: "x86_64".into(), status: "online".into(),
            apps: Vec::new(),
        };
        let old = serde_json::to_string(&p).unwrap();
        let merged = merge_offline(&old, "emulator-5556").expect("parse");
        assert_eq!(merged.serial, "EMULATOR37X3X10X0");
        assert_eq!(merged.status, "offline");
        assert_eq!(merged.kind, "emulator");
        assert_eq!(merged.abi, "x86_64");
    }

    #[test]
    fn caps_cover_emu_real_and_arch() {
        let emu = DeviceProfile {
            serial: "s".into(), kind: "emulator".into(), model: String::new(),
            vendor: String::new(), hardware: String::new(), abi: "x86_64".into(),
            android: String::new(), platform: String::new(), abilist: String::new(), status: String::new(),
            apps: Vec::new(),
        };
        let caps = device_caps(&emu);
        assert_eq!(caps, vec!["android", "android-emu", "android-x86_64"]);
    }

    #[test]
    fn package_ids_map_to_app_caps() {
        let pkgs: Vec<String> = [
            "package:com.tencent.mm",
            "package:com.android.chrome",
            "package:cn.wps.moffice_eng",
            "package:org.some.unknown",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let caps = app_caps_from_packages(&pkgs);
        assert_eq!(caps, vec!["app:chrome", "app:wechat", "app:wps"]);
        assert!(app_caps_from_packages(&[]).is_empty());
    }

    #[test]
    fn apps_field_survives_json_roundtrip() {
        let mut p = profile_from(
            &DeviceProps { qemu: Some("1".into()), ..Default::default() },
            "emulator-5556",
        );
        p.apps = vec!["com.tencent.mm".to_string()];
        let j = serde_json::to_string(&p).unwrap();
        assert!(j.contains("com.tencent.mm"));
        let back: DeviceProfile = serde_json::from_str(&j).unwrap();
        assert_eq!(back.apps.len(), 1);
        // old profiles without the field still deserialize (serde default)
        let legacy = r#"{"serial":"s","type":"emu","model":"","vendor":"","hardware":"","abi":"","android":""}"#;
        let old: DeviceProfile = serde_json::from_str(legacy).unwrap();
        assert!(old.apps.is_empty());
    }

    #[test]
    fn profile_json_shape_matches_spec() {
        let p = DeviceProps {
            serialno: Some("EMULATOR37X3X10X0".into()), qemu: Some("1".into()),
            hardware: Some("ranchu".into()), model: Some("sdk_gphone64_x86_64".into()),
            vendor: Some("Google".into()), abi: Some("x86_64".into()),
            android: Some("13".into()), abilist: Some("x86_64".into()),
            platform: Some(String::new()),
        };
        let j = serde_json::to_value(profile_from(&p, "emulator-5556")).unwrap();
        for key in ["serial", "type", "model", "vendor", "hardware", "abi", "android"] {
            assert!(j.get(key).is_some(), "missing spec field {key}: {j}");
        }
        assert_eq!(j["type"], "emulator");
        assert_eq!(j["serial"], "EMULATOR37X3X10X0");
        assert_eq!(j["abi"], "x86_64");
    }
}
