// SPDX-License-Identifier: MIT
//! Names for new images (`sprocket image --ask`): built from the machine's
//! name, the disk's format or capacity, its volume serial number when it
//! has one usable serial, and a description, as
//! `NAME-disc-FORMAT[-SERIAL][-DESCRIPTION].img`. For example
//! `miles-disc-1440k-1A2B-3C4D.img` or `julian-disc-80mb-dos-and-games.img`.
//!
//! A disk with no usable serial (none at all, several partitions each with
//! its own, or an extended partition that may hold more) has no serial in
//! its name and must have a description, so that two such disks of one
//! machine are not named alike.

use super::map::{Naming, Origin};
use crate::native::storage::{self, Geometry, Volumes};

/// The conventional PC floppy formats by geometry, and their names.
const FLOPPIES: [(u16, u8, u8, &str); 8] = [
    (40, 1, 8, "160k"),
    (40, 1, 9, "180k"),
    (40, 2, 8, "320k"),
    (40, 2, 9, "360k"),
    (80, 2, 9, "720k"),
    (80, 2, 15, "1200k"),
    (80, 2, 18, "1440k"),
    (80, 2, 36, "2880k"),
];

/// Longest machine name and description in a file name.
const MAX_PART: usize = 40;

/// What the disk says about its volume serial numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Serial {
    /// One volume, with this serial.
    One(u32),
    /// No usable serial: why not.
    Unusable(&'static str),
    /// The server did not say; the operator may know it.
    Unknown,
}

impl Serial {
    /// Judge the volumes a server reported (`None` if it did not).
    pub fn of(volumes: Option<&Volumes>) -> Self {
        let Some(v) = volumes else {
            return Serial::Unknown;
        };
        if v.extended {
            // Its logical drives are not listed, so one serial cannot be
            // said to name the disk.
            return Serial::Unusable("it has an extended partition");
        }
        match v.serials[..] {
            [] => Serial::Unusable("no volume was found on it"),
            [0] => Serial::Unusable("its volume has no serial number"),
            [serial] => Serial::One(serial),
            _ => Serial::Unusable("it has more than one partition"),
        }
    }
}

/// A part of a file name: ASCII letters, digits and `.`, with every other
/// run of characters made one `-`, in lower case, at most 40 characters,
/// and with no `-` or `.` at either end. Empty if nothing is left.
pub fn sanitize(text: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            if gap && !out.is_empty() {
                out.push('-');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    out.truncate(MAX_PART);
    out.trim_matches(['-', '.']).to_string()
}

/// A disk's format or capacity for its name, from the geometry it is
/// imaged by (if any) and its size in bytes:
///
/// - a removable disk in a conventional PC floppy format: the format's
///   name, such as `360k` or `1440k`;
/// - a removable disk in any other geometry: the geometry, such as
///   `80x2x21`, so that unusual formats are never named alike;
/// - a removable disk without a geometry: its exact size in kilobytes;
/// - a fixed disk: its capacity in megabytes (of 1,048,576 bytes), whole
///   from 10 MB (`80mb`), to one decimal below (`2.9mb`).
pub fn format(removable: bool, geometry: Option<Geometry>, bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if removable {
        return match geometry {
            Some(g) => FLOPPIES
                .iter()
                .find(|f| (f.0, f.1, f.2) == (g.cylinders, g.heads, g.sectors))
                .map_or_else(
                    || format!("{}x{}x{}", g.cylinders, g.heads, g.sectors),
                    |f| f.3.to_string(),
                ),
            None => format!("{}k", bytes.div_ceil(1024)),
        };
    }
    if bytes >= 10 * MB {
        format!("{}mb", (bytes + MB / 2) / MB)
    } else {
        format!("{:.1}mb", bytes as f64 / MB as f64)
    }
}

/// A volume serial number as typed: `1A2B-3C4D` or `1a2b3c4d`. Zero is
/// not a serial number.
pub fn parse_serial(text: &str) -> Option<u32> {
    let hex: String = text.trim().chars().filter(|&c| c != '-').collect();
    if hex.len() != 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let (high, low) = text.trim().split_once('-').unwrap_or(("", ""));
    if text.contains('-') && (high.len() != 4 || low.len() != 4) {
        return None;
    }
    u32::from_str_radix(&hex, 16).ok().filter(|&s| s != 0)
}

/// The parts of an image's name, before they become one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parts {
    /// The machine's name as advertised or typed (not yet sanitized).
    pub machine: String,
    pub machine_from: Origin,
    /// From [`format`].
    pub format: String,
    pub serial: Option<u32>,
    pub serial_from: Option<Origin>,
    /// As typed; empty for none.
    pub description: String,
}

impl Parts {
    /// Whether these parts are enough for a name: a machine, and a
    /// description where there is no serial.
    pub fn check(&self) -> Result<(), &'static str> {
        if sanitize(&self.machine).is_empty() {
            return Err("the machine name needs a letter or digit");
        }
        if self.serial.is_none() && sanitize(&self.description).is_empty() {
            return Err("a disk without a usable serial number needs a description");
        }
        Ok(())
    }

    /// The file name: `NAME-disc-FORMAT[-SERIAL][-DESCRIPTION].img`.
    pub fn file_name(&self) -> String {
        let mut parts = vec![
            sanitize(&self.machine),
            "disc".to_string(),
            self.format.clone(),
        ];
        parts.extend(self.serial.map(storage::format_serial));
        let description = sanitize(&self.description);
        if !description.is_empty() {
            parts.push(description);
        }
        format!("{}.img", parts.join("-"))
    }

    /// The record of these parts kept in the map and manifest.
    pub fn naming(&self) -> Naming {
        let description = self.description.trim();
        Naming {
            machine: self.machine.trim().to_string(),
            machine_from: self.machine_from,
            format: self.format.clone(),
            serial: self.serial.map(storage::format_serial),
            serial_from: self.serial.and(self.serial_from),
            description: (!description.is_empty()).then(|| description.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(serial: Option<u32>, description: &str) -> Parts {
        Parts {
            machine: "Miles".to_string(),
            machine_from: Origin::Advertised,
            format: "1440k".to_string(),
            serial,
            serial_from: serial.map(|_| Origin::Advertised),
            description: description.to_string(),
        }
    }

    #[test]
    fn components_are_sanitized() {
        assert_eq!(sanitize("Miles"), "miles");
        assert_eq!(sanitize("  DOS 6.22 / Games!  "), "dos-6.22-games");
        assert_eq!(sanitize("../../etc/passwd"), "etc-passwd");
        assert_eq!(sanitize("a_b\\c:d*e?f\"g<h>i|j"), "a-b-c-d-e-f-g-h-i-j");
        assert_eq!(sanitize("...-"), "");
        assert_eq!(sanitize("Größe"), "gr-e");
        assert_eq!(sanitize(&"x".repeat(60)).len(), 40);
    }

    fn chs(cylinders: u16, heads: u8, sectors: u8) -> Option<Geometry> {
        Some(Geometry {
            cylinders,
            heads,
            sectors,
            first_sector: 1,
        })
    }

    #[test]
    fn formats_and_capacities() {
        let floppy =
            |g: Option<Geometry>| format(true, g, g.map_or(0, |g| u64::from(g.units()) * 512));
        assert_eq!(floppy(chs(40, 2, 9)), "360k");
        assert_eq!(floppy(chs(80, 2, 9)), "720k");
        assert_eq!(floppy(chs(80, 2, 15)), "1200k");
        assert_eq!(floppy(chs(80, 2, 18)), "1440k");
        assert_eq!(floppy(chs(40, 1, 8)), "160k");
        assert_eq!(floppy(chs(80, 2, 36)), "2880k");
        // The same capacity in other geometries is not named as a format.
        assert_eq!(floppy(chs(40, 2, 18)), "40x2x18");
        assert_eq!(floppy(chs(80, 2, 21)), "80x2x21");
        assert_eq!(floppy(chs(82, 2, 18)), "82x2x18");
        assert_eq!(format(true, None, 1_474_560), "1440k");
        assert_eq!(format(false, None, 83_675_136), "80mb");
        assert_eq!(format(false, chs(615, 4, 17), 21_411_840), "20mb");
        assert_eq!(format(false, None, 3_063_808), "2.9mb");
    }

    #[test]
    fn serials_as_typed() {
        assert_eq!(parse_serial("1A2B-3C4D"), Some(0x1A2B_3C4D));
        assert_eq!(parse_serial(" 1a2b3c4d "), Some(0x1A2B_3C4D));
        assert_eq!(parse_serial("1A2B3-C4D"), None);
        assert_eq!(parse_serial("1A2B-3C4"), None);
        assert_eq!(parse_serial("GGGG-0000"), None);
        assert_eq!(parse_serial("0000-0000"), None);
        assert_eq!(parse_serial(""), None);
    }

    #[test]
    fn serial_rules() {
        let of = |serials: &[u32], extended: bool| {
            Serial::of(Some(&Volumes {
                serials: serials.to_vec(),
                extended,
            }))
        };
        assert_eq!(Serial::of(None), Serial::Unknown);
        assert_eq!(of(&[7], false), Serial::One(7));
        assert!(matches!(of(&[0], false), Serial::Unusable(_)));
        assert!(matches!(of(&[], false), Serial::Unusable(_)));
        assert!(matches!(of(&[7, 8], false), Serial::Unusable(_)));
        // An extended partition, alone or beside a primary FAT volume.
        assert_eq!(
            of(&[], true),
            Serial::Unusable("it has an extended partition")
        );
        assert_eq!(
            of(&[7], true),
            Serial::Unusable("it has an extended partition")
        );
    }

    #[test]
    fn names_are_predictable() {
        let with_serial = parts(Some(0x1A2B_3C4D), "");
        assert_eq!(with_serial.check(), Ok(()));
        assert_eq!(with_serial.file_name(), "miles-disc-1440k-1A2B-3C4D.img");
        assert_eq!(
            parts(Some(0x1A2B_3C4D), "Disk 1 of 3").file_name(),
            "miles-disc-1440k-1A2B-3C4D-disk-1-of-3.img"
        );
        // Without a serial, a description is required.
        assert!(parts(None, "").check().is_err());
        assert!(parts(None, " !! ").check().is_err());
        let games = parts(None, "Games");
        assert_eq!(games.check(), Ok(()));
        assert_eq!(games.file_name(), "miles-disc-1440k-games.img");
        let mut julian = parts(None, "DOS and Games");
        julian.machine = "julian".to_string();
        julian.format = "80mb".to_string();
        assert_eq!(julian.file_name(), "julian-disc-80mb-dos-and-games.img");
        let mut nameless = parts(Some(1), "");
        nameless.machine = "?".to_string();
        assert!(nameless.check().is_err());
    }

    #[test]
    fn naming_records_where_parts_came_from() {
        let mut p = parts(Some(0x1A2B_3C4D), "  Disk 1 ");
        p.machine = " julian ".to_string();
        p.machine_from = Origin::Operator;
        let n = p.naming();
        assert_eq!(n.machine, "julian");
        assert_eq!(n.machine_from, Origin::Operator);
        assert_eq!(n.serial.as_deref(), Some("1A2B-3C4D"));
        assert_eq!(n.serial_from, Some(Origin::Advertised));
        assert_eq!(n.description.as_deref(), Some("Disk 1"));
        let n = parts(None, "games").naming();
        assert_eq!((n.serial, n.serial_from), (None, None));
    }
}
