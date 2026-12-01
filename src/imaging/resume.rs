// SPDX-License-Identifier: MIT
//! Finding images to resume (`sprocket image --resume`): the progress
//! maps in a directory whose images still have work to do, judged only by
//! their maps, which are checked as they load. A manifest is never
//! trusted for this, nor an image's length: either may be stale.
//!
//! An image is offered when its map shows units missing, or units a
//! recovery pass would reread (failed, suspect by the client's status, or
//! conflicting), and when it can be verified on resume: its map records
//! the machine's advertised name and a fingerprint. Anything that would
//! stop it from being resumed safely (an unusable map or reread log, a
//! missing image, an image longer than the disk) is reported, and the
//! files are left as they are. Nothing here writes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::capture::{Expected, Paths};
use super::manifest;
use super::map::{Counts, Host, Map};
use super::reads::Log;

/// An image that can be resumed.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub paths: Paths,
    pub map: Map,
    /// The map's counts, with captured units beyond the end of a short
    /// image counted as missing, as resuming will.
    pub counts: Counts,
    /// Units a recovery pass would reread.
    pub recoverable: u64,
    /// The map and image as judged, for the capture to check that they
    /// have not changed since.
    pub expected: Expected,
}

/// What a directory holds.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// Images to offer, by file name.
    pub candidates: Vec<Candidate>,
    /// Problems with images that are not offered, or with how they will
    /// be resumed, one line each.
    pub warnings: Vec<String>,
    /// Images whose maps show every unit captured cleanly.
    pub complete: usize,
}

impl Candidate {
    /// One line for choosing it: its file name and how far along it is.
    pub fn describe(&self) -> String {
        let c = &self.counts;
        let units = self.map.units();
        let done = c.captured + c.skipped;
        let mut percent = (done * 100).checked_div(u64::from(units)).unwrap_or(100);
        if done < u64::from(units) {
            percent = percent.min(99);
        }
        let mut text = format!(
            "{}: {done} of {units} units ({percent}%)",
            self.paths.image.display()
        );
        for (n, what) in [
            (c.failed, "failed"),
            (c.suspect, "suspect"),
            (c.conflicting, "conflicting"),
        ] {
            if n > 0 {
                text.push_str(&format!(", {n} {what}"));
            }
        }
        text
    }
}

/// Look in `dir` (not below it) for images to resume.
pub fn find(dir: &Path) -> io::Result<Found> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.len() > ".img.map".len() && n.ends_with(".img.map"))
        .collect();
    names.sort();
    let mut found = Found::default();
    for name in names {
        let image = name.strip_suffix(".map").expect("filtered on it");
        let image = if dir == Path::new(".") {
            PathBuf::from(image)
        } else {
            dir.join(image)
        };
        match judge(Paths::new(&image)) {
            Judged::Offer(candidate, warning) => {
                found.warnings.extend(warning);
                found.candidates.push(*candidate);
            }
            Judged::Complete => found.complete += 1,
            Judged::Refuse(why) => found
                .warnings
                .push(format!("{}: not offered: {why}", image.display())),
        }
    }
    Ok(found)
}

enum Judged {
    /// With a warning about how it will be resumed, if any.
    Offer(Box<Candidate>, Option<String>),
    Complete,
    Refuse(String),
}

fn judge(paths: Paths) -> Judged {
    let refuse = Judged::Refuse;
    // Links are never followed: a resume writes to all of these.
    if let Some((path, what)) = paths.irregular() {
        return refuse(format!(
            "{} is {what}; --resume uses only regular files, and leaves it as it is",
            path.display()
        ));
    }
    let loaded = fs::read(&paths.map)
        .map_err(super::map::LoadError::Io)
        .and_then(|bytes| Ok((Map::from_bytes(&bytes)?, manifest::sha256(&bytes))));
    let (map, map_sha256) = match loaded {
        Ok(loaded) => loaded,
        Err(e) => {
            return refuse(format!(
                "{} ({e}); it is left as it is",
                paths.map.display()
            ));
        }
    };
    let image_len = match fs::symlink_metadata(&paths.image) {
        Ok(m) => m.len(),
        Err(_) => {
            return refuse(format!(
                "its image {} is missing; the map is left as it is",
                paths.image.display()
            ));
        }
    };
    let mut trimmed = map.clone();
    trimmed.trim_to(image_len);
    let counts = trimmed.counts();
    let recoverable = trimmed.recoverable();
    if counts.missing == 0 && recoverable == 0 {
        return Judged::Complete;
    }
    let capacity = u64::from(map.units()) * u64::from(map.source.unit_size);
    if image_len > capacity {
        return refuse(format!(
            "the image is {image_len} bytes, longer than the {capacity} bytes of the disk its \
             map describes"
        ));
    }
    if let Err(e) = Log::open(&paths.reads) {
        return refuse(format!("its reread log is unusable ({e})"));
    }
    let explicit = format!(
        "to resume it with questions instead, run sprocket image --device {} --output {}",
        map.source.device,
        paths.image.display()
    );
    match &map.source.host {
        Host::Advertised { .. } => {}
        Host::Unrecorded => {
            return refuse(format!(
                "its map does not record which machine was imaged (it was made before machine \
                 names were recorded), so it cannot be verified; {explicit}"
            ));
        }
        Host::Unknown => {
            return refuse(format!(
                "the server advertised no machine name when imaging started, so it cannot be \
                 verified; {explicit}"
            ));
        }
    }
    if map.fingerprint.is_empty() {
        return refuse(format!(
            "its map has no fingerprint to verify the disk by; {explicit}"
        ));
    }
    let lost = counts.missing - map.counts().missing;
    let warning = (lost > 0).then(|| {
        format!(
            "{}: the image is shorter than its map says; {lost} units past its end will be read \
             again",
            paths.image.display()
        )
    });
    Judged::Offer(
        Box::new(Candidate {
            paths,
            map,
            counts,
            recoverable,
            expected: Expected {
                map_sha256,
                image_len,
            },
        }),
        warning,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imaging::map::{Entry, Mode, Print, Source, State};

    fn source(host: Host) -> Source {
        Source {
            device: 1,
            label: "memory".to_string(),
            kind: "fixed".to_string(),
            unit_size: 512,
            unit_count: 100,
            geometry: None,
            reported_geometry: None,
            drive_geometry: None,
            bios_drive: Some(0x80),
            client_platform: "dos".to_string(),
            client_version: "1".to_string(),
            host,
            volumes: None,
            extended_partition: false,
        }
    }

    fn miles() -> Host {
        Host::from_name(Some("miles"))
    }

    /// `NAME.img` in `dir`, `len` bytes, with a map of 100 units whose
    /// units `0..captured` are captured, and `change` applied.
    fn image(dir: &Path, name: &str, host: Host, captured: u32, change: impl FnOnce(&mut Map)) {
        let mut map = Map::new(source(host), Mode::Raw);
        map.fingerprint.push(Print {
            unit: 0,
            sha256: "00".to_string(),
        });
        let entry = Entry {
            state: State::Captured,
            attempts: 1,
            ..Entry::MISSING
        };
        map.set(0, captured, entry);
        change(&mut map);
        let image = dir.join(name);
        fs::write(&image, vec![0; 100 * 512]).unwrap();
        map.save(&Paths::new(&image).map).unwrap();
    }

    fn names(found: &Found) -> Vec<String> {
        found
            .candidates
            .iter()
            .map(|c| {
                c.paths
                    .image
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn nothing_to_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let found = find(tmp.path()).unwrap();
        assert!(found.candidates.is_empty() && found.warnings.is_empty());
        // A complete image, and an image without a map, are not offered.
        image(tmp.path(), "done.img", miles(), 100, |_| {});
        fs::write(tmp.path().join("plain.img"), b"").unwrap();
        let found = find(tmp.path()).unwrap();
        assert!(found.candidates.is_empty() && found.warnings.is_empty());
        assert_eq!(found.complete, 1);
    }

    #[test]
    fn images_with_work_left_are_offered_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let captured = |code, conflict, reread_failures| Entry {
            state: State::Captured,
            attempts: 2,
            code,
            conflict,
            reread_failures,
            ..Entry::MISSING
        };
        // Interrupted: units missing (and its image already full size).
        image(dir, "d-interrupted.img", miles(), 40, |_| {});
        // Every unit read, some failed.
        image(dir, "c-failed.img", miles(), 100, |m| {
            m.set(
                7,
                9,
                Entry {
                    state: State::Failed,
                    code: 0x8000,
                    ..Entry::MISSING
                },
            )
        });
        image(dir, "b-suspect.img", miles(), 100, |m| {
            m.set(3, 4, captured(0x11, false, 0));
            m.set(5, 6, captured(0, false, 1));
        });
        image(dir, "a-conflicting.img", miles(), 100, |m| {
            m.set(3, 4, captured(0, true, 0))
        });
        image(dir, "e-done.img", miles(), 100, |_| {});
        // Suspect only for a reread that failed: nothing left to do.
        image(dir, "f-reread.img", miles(), 100, |m| {
            m.set(5, 6, captured(0, false, 1))
        });
        // A manifest that says complete does not matter.
        fs::write(
            dir.join("d-interrupted.img.json"),
            r#"{"status":"complete"}"#,
        )
        .unwrap();

        let found = find(dir).unwrap();
        assert_eq!(
            names(&found),
            [
                "a-conflicting.img",
                "b-suspect.img",
                "c-failed.img",
                "d-interrupted.img"
            ]
        );
        assert!(found.warnings.is_empty(), "{:?}", found.warnings);
        assert_eq!(found.complete, 2);
        let line = |i: usize| found.candidates[i].describe();
        assert!(line(0).ends_with("a-conflicting.img: 100 of 100 units (100%), 1 conflicting"));
        assert!(
            line(1).ends_with(": 100 of 100 units (100%), 2 suspect"),
            "{}",
            line(1)
        );
        assert!(
            line(2).ends_with(": 98 of 100 units (98%), 2 failed"),
            "{}",
            line(2)
        );
        assert!(line(3).ends_with(": 40 of 100 units (40%)"), "{}", line(3));
        // What was judged, to check against when resuming.
        let c = &found.candidates[3];
        assert_eq!(c.expected.image_len, 100 * 512);
        assert_eq!(
            c.expected.map_sha256,
            manifest::sha256(&fs::read(&c.paths.map).unwrap())
        );
        let work = |i: usize| {
            let c = &found.candidates[i];
            (c.counts.missing, c.recoverable)
        };
        assert_eq!(work(3), (60, 0));
        assert_eq!(work(2), (0, 2));
        assert_eq!(work(1), (0, 1));
    }

    #[test]
    fn what_cannot_be_resumed_is_reported_and_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // A damaged map.
        image(dir, "a-damaged.img", miles(), 10, |_| {});
        let map = dir.join("a-damaged.img.map");
        let mut bytes = fs::read(&map).unwrap();
        bytes[5] ^= 1;
        fs::write(&map, &bytes).unwrap();
        // A map whose image is gone.
        image(dir, "b-gone.img", miles(), 10, |_| {});
        fs::remove_file(dir.join("b-gone.img")).unwrap();
        // Maps from before machine names were recorded, or from a server
        // that advertised none.
        image(dir, "c-legacy.img", Host::Unrecorded, 10, |_| {});
        image(dir, "d-nameless.img", Host::Unknown, 10, |_| {});
        // No fingerprint.
        image(dir, "e-unprinted.img", miles(), 10, |m| {
            m.fingerprint.clear()
        });
        // An image longer than its disk.
        image(dir, "f-long.img", miles(), 10, |_| {});
        fs::write(dir.join("f-long.img"), vec![0; 100 * 512 + 1]).unwrap();
        // A reread log that does not parse.
        image(dir, "g-log.img", miles(), 10, |_| {});
        fs::write(dir.join("g-log.img.reads"), "not json\n").unwrap();
        let before: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                (p.clone(), fs::read(&p).unwrap())
            })
            .collect();

        let found = find(dir).unwrap();
        assert!(found.candidates.is_empty());
        let w = &found.warnings;
        assert_eq!(w.len(), 7, "{w:#?}");
        assert!(w[0].contains("a-damaged.img: not offered") && w[0].contains("check failed"));
        assert!(w[1].contains("b-gone.img is missing"));
        assert!(w[2].contains("before machine names were recorded"));
        assert!(w[2].contains("sprocket image --device 1 --output"));
        assert!(w[3].contains("advertised no machine name"));
        assert!(w[4].contains("no fingerprint"));
        assert!(w[5].contains("longer than"));
        assert!(w[6].contains("reread log is unusable"));
        for (path, bytes) in before {
            assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    }

    #[test]
    fn a_short_image_is_offered_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        image(tmp.path(), "short.img", miles(), 100, |_| {});
        fs::write(tmp.path().join("short.img"), vec![0; 90 * 512]).unwrap();
        let found = find(tmp.path()).unwrap();
        assert_eq!(names(&found), ["short.img"]);
        assert_eq!(found.candidates[0].counts.missing, 10);
        assert!(found.warnings[0].contains("10 units past its end will be read again"));
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("here");
        let away = tmp.path().join("away");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&away).unwrap();
        // One image for each file of it that is a link, or a directory.
        let cases = [
            ("a.img", "a link to an image elsewhere"),
            ("b.img.map", "a link to a map elsewhere"),
            ("c.img.json", "a link to a manifest"),
            ("d.img.reads", "a link to a log"),
            ("e.img.map.tmp", "a dangling link"),
            ("f.img.json.tmp", "a directory"),
        ];
        for (file, what) in cases {
            let name = &file[..file.find(".img").unwrap() + 4];
            image(&dir, name, miles(), 10, |_| {});
            let here = dir.join(file);
            let there = away.join(file);
            match what {
                "a dangling link" => symlink(&there, &here).unwrap(),
                "a directory" => fs::create_dir(&here).unwrap(),
                _ => {
                    if here.exists() {
                        fs::rename(&here, &there).unwrap();
                    } else {
                        fs::write(&there, b"").unwrap();
                    }
                    symlink(&there, &here).unwrap();
                }
            }
        }
        let away_before: Vec<_> = fs::read_dir(&away)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                (p.clone(), fs::read(&p).unwrap())
            })
            .collect();

        let found = find(&dir).unwrap();
        assert!(found.candidates.is_empty(), "{:?}", names(&found));
        assert_eq!(found.warnings.len(), cases.len(), "{:#?}", found.warnings);
        for ((file, _), warning) in cases.iter().zip(&found.warnings) {
            let what = if file.starts_with('f') {
                "is a directory"
            } else {
                "is a symbolic link"
            };
            assert!(warning.contains(&format!("{file} {what}")), "{warning}");
        }
        assert!(!away.join("e.img.map.tmp").exists());
        for (path, bytes) in away_before {
            assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    }
}
