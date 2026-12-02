//! What the EDID the kernel exposes in sysfs says about a monitor: its
//! physical size and its identity. sway's IPC has no physical size, but
//! Mutter's DisplayConfig reports one ("width-mm", "height-mm") and
//! gnome-control-center shows the diagonal computed from it. GNOME
//! identifies a monitor by the EDID's vendor, product and serial, which
//! sway reports differently (the vendor's name instead of its code).

use std::fs;
use std::path::Path;

const SYSFS_DRM: &str = "/sys/class/drm";
const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Physical width and height in millimetres of the monitor on `connector`
/// (sway's output name, such as "DP-1"), or None when it is unknown.
pub fn physical_size_mm(connector: &str) -> Option<(i32, i32)> {
    physical_size_mm_in(Path::new(SYSFS_DRM), connector)
}

/// Same as `physical_size_mm`, with the sysfs DRM class directory given.
/// sway names DRM outputs after their connector, and sysfs names them
/// "card<N>-<connector>".
pub fn physical_size_mm_in(drm: &Path, connector: &str) -> Option<(i32, i32)> {
    edids_in(drm, connector).find_map(|edid| size_from_edid(&edid))
}

/// The EDIDs of the sysfs entries "card<N>-<connector>" under `drm`.
fn edids_in<'a>(drm: &Path, connector: &'a str) -> impl Iterator<Item = Vec<u8>> + 'a {
    let suffix = format!("-{connector}");
    fs::read_dir(drm)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(move |entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_suffix(&suffix)
                .and_then(|card| card.strip_prefix("card"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|entry| fs::read(entry.path().join("edid")).ok())
}

/// How GNOME identifies the monitor on `connector` (sway's output name):
/// connector, vendor, product and serial, or None without a valid EDID.
pub fn monitor_spec(connector: &str) -> Option<(String, String, String, String)> {
    monitor_spec_in(Path::new(SYSFS_DRM), connector)
}

/// Same as `monitor_spec`, with the sysfs DRM class directory given.
///
/// The connector is named as GNOME names it (see [`gnome_connector`]). The
/// vendor is the EDID's three-letter manufacturer code. The product is the
/// display product name descriptor, else the product code as "0x%04x"; the
/// serial is the serial number descriptor, else the serial number as
/// "0x%08x" (as gnome-flashback and Mutter do).
pub fn monitor_spec_in(drm: &Path, connector: &str) -> Option<(String, String, String, String)> {
    let (vendor, product, serial) =
        edids_in(drm, connector).find_map(|edid| ids_from_edid(&edid))?;
    Some((gnome_connector(connector), vendor, product, serial))
}

/// GNOME's name for sway's connector `name`. Mutter and the X11 modesetting
/// driver name HDMI type A connectors "HDMI-<n>" where the kernel (and so
/// sway) says "HDMI-A-<n>"; the other names agree.
pub fn gnome_connector(name: &str) -> String {
    match name.strip_prefix("HDMI-A-") {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => format!("HDMI-{n}"),
        _ => name.to_string(),
    }
}

/// A display descriptor string: up to 13 bytes, ending at the first line
/// feed, with NUL bytes read as spaces.
fn descriptor_string(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .take(13)
        .take_while(|&&b| b != 0x0a)
        .map(|&b| if b == 0 { b' ' } else { b })
        .collect()
}

/// Vendor, product and serial from a valid EDID base block.
pub fn ids_from_edid(edid: &[u8]) -> Option<(String, String, String)> {
    if edid.len() < 128 || edid[..8] != EDID_HEADER {
        return None;
    }
    let id = u16::from_be_bytes([edid[8], edid[9]]);
    let vendor: String = [10, 5, 0]
        .iter()
        .map(|shift| char::from(b'@' + ((id >> shift) & 0x1f) as u8))
        .collect();
    let product_code = u16::from_le_bytes([edid[10], edid[11]]);
    let serial_number = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
    let (mut name, mut serial) = (None, None);
    for descriptor in edid[54..126].chunks(18) {
        if descriptor[0] != 0 || descriptor[1] != 0 {
            continue;
        }
        match descriptor[3] {
            0xfc => name = Some(descriptor_string(&descriptor[5..])),
            0xff => serial = Some(descriptor_string(&descriptor[5..])),
            _ => {}
        }
    }
    let text = |bytes: Option<Vec<u8>>| {
        bytes
            .filter(|b| !b.is_empty())
            .and_then(|b| String::from_utf8(b).ok())
    };
    Some((
        vendor,
        text(name).unwrap_or_else(|| format!("0x{product_code:04x}")),
        text(serial).unwrap_or_else(|| format!("0x{serial_number:08x}")),
    ))
}

/// The screen size from the EDID base block (bytes 21 and 22, in cm), as
/// the kernel reports it to Mutter. None when the EDID is not valid or gives
/// no size (both bytes 0, or an aspect ratio instead of a size).
pub fn size_from_edid(edid: &[u8]) -> Option<(i32, i32)> {
    if edid.len() < 128 || edid[..8] != EDID_HEADER {
        return None;
    }
    let (width_cm, height_cm) = (edid[21], edid[22]);
    if width_cm == 0 || height_cm == 0 {
        return None;
    }
    Some((i32::from(width_cm) * 10, i32::from(height_cm) * 10))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn edid(width_cm: u8, height_cm: u8) -> Vec<u8> {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&EDID_HEADER);
        edid[21] = width_cm;
        edid[22] = height_cm;
        edid
    }

    #[test]
    fn size_in_mm_from_cm() {
        assert_eq!(size_from_edid(&edid(60, 34)), Some((600, 340)));
    }

    #[test]
    fn no_size_without_both_dimensions() {
        // Projectors give 0/0; EDID 1.4 puts an aspect ratio in one byte.
        assert_eq!(size_from_edid(&edid(0, 0)), None);
        assert_eq!(size_from_edid(&edid(79, 0)), None);
    }

    #[test]
    fn no_size_from_an_invalid_edid() {
        assert_eq!(size_from_edid(&[]), None);
        assert_eq!(size_from_edid(&edid(60, 34)[..127]), None);
        let mut bad = edid(60, 34);
        bad[0] = 0xff;
        assert_eq!(size_from_edid(&bad), None);
    }

    /// An EDID from Dell ("DEL"), product code 0xa0b1, serial number
    /// 0x01020304, with the given name and serial descriptors.
    fn identified(name: Option<&[u8]>, serial: Option<&[u8]>) -> Vec<u8> {
        let mut edid = edid(52, 32);
        edid[8..10].copy_from_slice(&[0x10, 0xac]);
        edid[10..12].copy_from_slice(&[0xb1, 0xa0]);
        edid[12..16].copy_from_slice(&[0x04, 0x03, 0x02, 0x01]);
        for (slot, (tag, text)) in [(0xfc, name), (0xff, serial)].into_iter().enumerate() {
            let Some(text) = text else { continue };
            let start = 54 + 18 * (slot + 1);
            edid[start + 3] = tag;
            edid[start + 5..start + 18].fill(0x20);
            edid[start + 5..start + 5 + text.len()].copy_from_slice(text);
        }
        edid
    }

    #[test]
    fn identity_from_descriptors_or_codes() {
        let ids = |name, serial| ids_from_edid(&identified(name, serial)).unwrap();
        assert_eq!(
            ids(Some(b"DELL U2415\n"), Some(b"7MT0167G1V0L\n")),
            ("DEL".into(), "DELL U2415".into(), "7MT0167G1V0L".into())
        );
        assert_eq!(
            ids(None, None),
            ("DEL".into(), "0xa0b1".into(), "0x01020304".into())
        );
        assert_eq!(ids(Some(b"A\0B\n"), Some(b"\n")).1, "A B");
        assert_eq!(ids(Some(b"A\0B\n"), Some(b"\n")).2, "0x01020304");
        assert_eq!(ids(Some(b"THIRTEENBYTES"), None).1, "THIRTEENBYTES");
        assert_eq!(ids_from_edid(&identified(None, None)[..127]), None);
    }

    #[test]
    fn hdmi_connectors_are_named_as_in_gnome() {
        assert_eq!(gnome_connector("HDMI-A-1"), "HDMI-1");
        assert_eq!(gnome_connector("HDMI-A-12"), "HDMI-12");
        assert_eq!(gnome_connector("HDMI-B-1"), "HDMI-B-1");
        assert_eq!(gnome_connector("DP-2"), "DP-2");
        assert_eq!(gnome_connector("eDP-1"), "eDP-1");
    }

    #[test]
    fn finds_the_connector_in_sysfs() {
        let drm = env::temp_dir().join(format!("displayd-edid-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&drm);
        for (dir, edid) in [
            ("card1-DP-1", edid(60, 34)),
            ("card1-DP-10", edid(70, 39)),
            ("card1-eDP-1", edid(31, 17)),
            ("card1-HDMI-A-1", Vec::new()), // nothing connected: empty edid
        ] {
            fs::create_dir_all(drm.join(dir)).unwrap();
            fs::write(drm.join(dir).join("edid"), edid).unwrap();
        }
        fs::create_dir_all(drm.join("card1")).unwrap();

        assert_eq!(physical_size_mm_in(&drm, "DP-1"), Some((600, 340)));
        assert_eq!(physical_size_mm_in(&drm, "eDP-1"), Some((310, 170)));
        assert_eq!(physical_size_mm_in(&drm, "HDMI-A-1"), None);
        assert_eq!(physical_size_mm_in(&drm, "HEADLESS-1"), None);
        assert_eq!(physical_size_mm_in(&drm.join("missing"), "DP-1"), None);
        assert_eq!(
            monitor_spec_in(&drm, "DP-1").map(|spec| spec.0),
            Some("DP-1".to_string())
        );
        assert_eq!(monitor_spec_in(&drm, "HDMI-A-1"), None);
        assert_eq!(monitor_spec_in(&drm, "HEADLESS-1"), None);
        fs::remove_dir_all(&drm).unwrap();
    }
}
