// SPDX-License-Identifier: MIT
//! Capture a client's disk into `NAME.img`, with its progress map
//! (`NAME.img.map`) and manifest (`NAME.img.json`), resuming from the map
//! when there is one (`docs/imaging.md`).
//!
//! A unit is marked captured only after the image has been synced past
//! it, so a crash at any point loses at most units that are then read
//! again. A request that gets no response leaves its units missing: the
//! link is restarted with a new session and the capture continues, after
//! checking that the client still has the same disk.
//!
//! Once every unit has been read, recovery passes (if asked for) reread
//! the failed, suspect and conflicting units one at a time. A failed unit
//! that now reads is captured; a suspect one that rereads the same with no
//! status is no longer suspect; one that rereads differently becomes
//! conflicting, with every version kept in the reread log
//! (`NAME.img.reads`). A captured unit whose reread fails keeps its data,
//! and the failure is recorded beside it, making it suspect.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::fat::{self, Volume};
use super::manifest::{self, Manifest};
use super::map::{self, Counts, Entry, LoadError, Map, Mode, Print, Source, State};
use super::reads::{self, Log};
use crate::native::link;
use crate::native::session::{self, ClientInfo, Session};
use crate::native::storage::{self, Address, CHS, Descriptor, DiskKind, LINEAR, ReadRequest, Unit};
use crate::transport::Transport;

/// Units read for the fingerprint: unit 0 and this many more spread across
/// the disk.
const SPREAD: u32 = 7;

/// Capture settings.
#[derive(Clone, Debug)]
pub struct Options {
    /// Device number from `STORAGE_LIST`.
    pub device: u8,
    /// Client-side retries per unit.
    pub retries: u8,
    /// Most units per request; 0 for as many as fit the payload.
    pub max_units: usize,
    /// Recovery passes over failed, suspect and conflicting units, once
    /// every unit has been read.
    pub recover: u32,
    /// Which units to read: `None` for a new image's default (raw) or a
    /// resumed image's own mode. A resumed image given another mode
    /// changes to it: to raw, its skipped units are read; to allocated,
    /// its FATs are read and the free clusters not yet read are skipped.
    pub mode: Option<Mode>,
    /// Image by this CHS geometry instead of the device's, which for a
    /// floppy is probed and can be wrong. It must fit within the drive's
    /// geometry. A resumed image keeps the geometry it was started with.
    pub geometry: Option<storage::Geometry>,
    /// How the image was named, recorded in a new image's map and
    /// manifest; a resumed image keeps its own.
    pub naming: Option<map::Naming>,
    /// Only start a new image: refuse to resume one that has a map.
    pub new_only: bool,
    /// For a strict resume: the image as it was chosen. A map or image
    /// that has changed since is refused before anything is written.
    pub expect: Option<Expected>,
    /// Only resume, and only an image whose machine and disk are verified
    /// (`image --resume`): the server must advertise the name recorded in
    /// the map, the disk must report the same kind, drive and volumes,
    /// and every fingerprint unit must read the same. Anything that does
    /// not match, or cannot be checked, is an error rather than a
    /// question, and nothing is written before the checks pass.
    pub strict: bool,
    /// Sync the image and save the map at least this often.
    pub sync_every: Duration,
    /// Times in a row to restart the link after a request gets no
    /// response, before giving up.
    pub reconnects: u32,
    pub session: session::Options,
    /// Stop abruptly, without syncing or saving, after this many
    /// responses: a crash, for tests.
    #[cfg(test)]
    pub halt_after: Option<usize>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            device: 0,
            retries: 3,
            max_units: 0,
            recover: 0,
            mode: None,
            geometry: None,
            naming: None,
            new_only: false,
            strict: false,
            expect: None,
            sync_every: Duration::from_secs(2),
            reconnects: 3,
            session: session::Options::default(),
            #[cfg(test)]
            halt_after: None,
        }
    }
}

/// An image as it was chosen to be resumed: the hash of its map's file,
/// byte for byte, and its image's length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub map_sha256: String,
    pub image_len: u64,
}

/// The files of one image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub image: PathBuf,
    pub map: PathBuf,
    pub manifest: PathBuf,
    pub reads: PathBuf,
}

impl Paths {
    /// Every file an image has or may have: these four, and the temporary
    /// files the map and manifest are written to before being renamed.
    pub fn all(&self) -> Vec<PathBuf> {
        let temp = |p: &Path| {
            let mut name = p.as_os_str().to_os_string();
            name.push(".tmp");
            PathBuf::from(name)
        };
        vec![
            self.image.clone(),
            self.map.clone(),
            self.manifest.clone(),
            self.reads.clone(),
            temp(&self.map),
            temp(&self.manifest),
        ]
    }

    /// Those of [`Paths::all`] that exist, counting a symbolic link that
    /// leads nowhere: a new image must not be written through one.
    pub fn existing(&self) -> Vec<PathBuf> {
        self.all()
            .into_iter()
            .filter(|p| p.symlink_metadata().is_ok())
            .collect()
    }

    /// The first of [`Paths::all`] that exists as anything but a regular
    /// file, and what it is: a symbolic link (even one to a regular file,
    /// or to nothing), a directory or something else. A strict resume
    /// writes through none of them.
    pub fn irregular(&self) -> Option<(PathBuf, &'static str)> {
        self.all().into_iter().find_map(|p| {
            let kind = p.symlink_metadata().ok()?.file_type();
            let what = if kind.is_file() {
                return None;
            } else if kind.is_symlink() {
                "a symbolic link"
            } else if kind.is_dir() {
                "a directory"
            } else {
                "not a regular file"
            };
            Some((p, what))
        })
    }

    /// `NAME.img`, `NAME.img.map`, `NAME.img.json` and `NAME.img.reads`.
    pub fn new(image: &Path) -> Self {
        let with = |ext: &str| {
            let mut name = image.as_os_str().to_os_string();
            name.push(ext);
            PathBuf::from(name)
        };
        Self {
            image: image.to_path_buf(),
            map: with(".map"),
            manifest: with(".json"),
            reads: with(".reads"),
        }
    }
}

/// Something the operator must agree to before the capture continues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// The device reports a different geometry than when imaging started.
    GeometryChanged { was: String, now: String },
    /// A fingerprint unit holds different data: probably another disk.
    FingerprintDiffers { unit: u32 },
    /// A fingerprint unit could not be read, so the disk is unverified.
    FingerprintUnreadable { unit: u32, why: String },
}

impl fmt::Display for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Question::GeometryChanged { was, now } => write!(
                f,
                "the device's geometry was {was} and is now {now}; it may be a different disk"
            ),
            Question::FingerprintDiffers { unit } => write!(
                f,
                "unit {unit} differs from when imaging started; it is probably a different disk"
            ),
            Question::FingerprintUnreadable { unit, why } => write!(
                f,
                "unit {unit} could not be read to check that this is the same disk ({why}); \
                 the disk is unverified"
            ),
        }
    }
}

/// Progress, for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Imaging started or resumed.
    Started {
        source: Source,
        resumed: bool,
        counts: Counts,
        units_per_read: usize,
    },
    /// A response was handled.
    Progress { counts: Counts },
    /// Allocated mode: reading the partition table and FATs, to find the
    /// free clusters.
    Planning,
    /// Allocated mode: the FAT volumes found, and the units of their free
    /// clusters not to be read.
    Planned { volumes: Vec<Volume>, skipped: u64 },
    /// Allocated mode, resuming: reading again the units of the partition
    /// tables, boot sectors and FATs that the plan relied on, to check
    /// they are unchanged.
    CheckingPlan { units: u64 },
    /// A unit could not be read.
    UnitFailed { unit: u32, code: u16 },
    /// A recovery pass is starting over this many units.
    Recovering { pass: u32, units: usize },
    /// A unit that had failed was read.
    Recovered { unit: u32 },
    /// A reread of a captured unit failed; the image keeps the data read
    /// before.
    RereadFailed { unit: u32, code: u16 },
    /// A reread returned different data than an earlier read.
    Conflict { unit: u32 },
    /// A request got no response; the link is being restarted.
    LinkLost(String),
}

#[derive(Debug)]
pub enum Error {
    /// A host file could not be read or written.
    Io(io::Error),
    Session(session::Error),
    /// The image exists without a progress map, so it is not ours to
    /// change.
    ImageExists(PathBuf),
    /// A new image was asked for, and this file of it already exists.
    NotNew(PathBuf),
    /// A file of a new image exists without the image and map it would
    /// belong to (a manifest or reread log left behind), so it is not
    /// ours to replace or add to.
    Orphaned(PathBuf),
    /// A strict resume was asked for, and there is no progress map.
    NotResumable(PathBuf),
    /// A strict resume could not verify that this is the machine and disk
    /// imaged before: why.
    Unverified(String),
    /// The progress map is damaged, so nothing says which of the image's
    /// units are good; the image and map are left as they are.
    MapUnusable {
        map: PathBuf,
        why: String,
    },
    NoStorage,
    NoDevice(u8),
    /// The device offers no addressing this host can use, or its units do
    /// not fit a response.
    Unreadable(String),
    /// The geometry asked for cannot be used with the device.
    BadGeometry(String),
    /// The device's units differ from the map's, so the map cannot apply.
    SourceChanged(String),
    /// Allocated mode cannot be used with this disk: why.
    NotAllocatable(String),
    /// The partition tables, boot sectors or FATs an allocated image's
    /// plan relied on have changed, or cannot be checked: why.
    PlanChanged(String),
    /// What an allocated image's plan relied on no longer holds in the
    /// map or image, so the plan was dropped and its skipped units made
    /// missing again: why.
    PlanDropped(String),
    /// The operator declined to continue.
    Declined(Question),
    /// The link stayed down after every restart.
    LinkLost(String),
    #[cfg(test)]
    Halted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Session(e) => write!(f, "{e}"),
            Error::ImageExists(path) => write!(
                f,
                "{} exists and has no progress map; refusing to overwrite it",
                path.display()
            ),
            Error::NotNew(path) => write!(
                f,
                "{} already exists; refusing to treat it as a new image",
                path.display()
            ),
            Error::Orphaned(path) => write!(
                f,
                "{} exists without the image and progress map it belongs to; refusing to \
                 replace or add to it (move it aside to start a new image)",
                path.display()
            ),
            Error::NotResumable(map) => write!(
                f,
                "{} does not exist, so there is nothing to resume",
                map.display()
            ),
            Error::Unverified(why) => write!(
                f,
                "cannot resume: {why}. Nothing was changed: --resume continues an image only \
                 when the server and disk are verified as the ones imaged before"
            ),
            Error::MapUnusable { map, why } => write!(
                f,
                "the progress map {} is unusable ({why}); the image and map are left \
                 untouched: image to a new file, or move them aside to start again",
                map.display()
            ),
            Error::NoStorage => {
                f.write_str("the server offers no disks (on DOS, start it with /D)")
            }
            Error::NoDevice(device) => write!(f, "the server has no device {device}"),
            Error::Unreadable(why) => write!(f, "cannot read the device: {why}"),
            Error::BadGeometry(why) => write!(f, "cannot image by that geometry: {why}"),
            Error::SourceChanged(why) => write!(
                f,
                "the device does not match the progress map ({why}); image it to a new file"
            ),
            Error::NotAllocatable(why) => write!(
                f,
                "cannot image in allocated mode: {why}. Nothing was skipped; what was read is \
                 kept. Image it in raw mode (--mode raw, which resumes this image), which reads \
                 every unit"
            ),
            Error::PlanChanged(why) => write!(
                f,
                "{why}. The free clusters found before may no longer be free, so this image \
                 is left as it was; image the disk to a new file"
            ),
            Error::PlanDropped(why) => write!(
                f,
                "{why}. The free clusters it found are no longer trusted: the plan is dropped, \
                 and the units it skipped are to be read. Run again to find the free clusters \
                 afresh, or with --mode raw to read every unit"
            ),
            Error::Declined(q) => write!(f, "stopped: {q}"),
            Error::LinkLost(why) => write!(f, "the link was lost ({why}); run again to resume"),
            #[cfg(test)]
            Error::Halted => f.write_str("halted"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<session::Error> for Error {
    fn from(e: session::Error) -> Self {
        Error::Session(e)
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub paths: Paths,
    pub counts: Counts,
    pub complete: bool,
    pub mode: Mode,
    pub unit_size: u16,
}

/// Capture device `options.device` from the server on `transport` into
/// `image`, resuming from its progress map if there is one. `confirm` is
/// asked before continuing with a disk that may not be the one imaged
/// before.
pub fn capture(
    transport: &mut dyn Transport,
    image: &Path,
    options: &Options,
    confirm: &mut dyn FnMut(&Question) -> bool,
    events: &mut dyn FnMut(&Event),
) -> Result<Summary, Error> {
    let paths = Paths::new(image);
    if options.new_only
        && let Some(path) = paths.existing().into_iter().next()
    {
        return Err(Error::NotNew(path));
    }
    if options.strict {
        refuse_irregular(&paths)?;
    }
    let existing = existing_map(&paths)?;
    if options.strict && existing.is_none() {
        return Err(Error::NotResumable(paths.map.clone()));
    }
    if let (Some(expected), Some((_, map_sha256))) = (&options.expect, &existing) {
        if *map_sha256 != expected.map_sha256 {
            return Err(Error::Unverified(format!(
                "{} has changed since the image was chosen",
                paths.map.display()
            )));
        }
        let len = fs::symlink_metadata(&paths.image)?.len();
        if len != expected.image_len {
            return Err(Error::Unverified(format!(
                "{} is {len} bytes, not the {} it was when chosen",
                paths.image.display(),
                expected.image_len
            )));
        }
    }
    let mut existing = existing.map(|(map, _)| map);
    let mut capture: Option<Capture> = None;
    let mut previous_session = None;
    let mut lost = 0;
    loop {
        let session_options = session::Options {
            previous_session,
            ..options.session.clone()
        };
        let mut session = match Session::connect(transport, &session_options, |_| {}) {
            Ok(session) => session,
            Err(e) => {
                if let Some(c) = capture.as_mut() {
                    c.finish()?;
                }
                return Err(e.into());
            }
        };
        previous_session = Some(session.session_id());
        let c = match capture.as_mut() {
            Some(c) => {
                c.recheck(&mut session, confirm)?;
                c
            }
            None => capture.insert(Capture::start(
                &mut session,
                &paths,
                existing.take(),
                options,
                confirm,
                events,
            )?),
        };
        match c.run(&mut session, events)? {
            None => {
                let summary = c.finish()?;
                let _ = session.close();
                return Ok(summary);
            }
            Some(why) => {
                c.flush()?;
                lost = if c.progressed { 1 } else { lost + 1 };
                if lost > options.reconnects {
                    c.finish()?;
                    return Err(Error::LinkLost(why));
                }
                events(&Event::LinkLost(why));
            }
        }
    }
}

/// For a strict resume: every file of the image that exists must be a
/// regular file, not a link to follow.
fn refuse_irregular(paths: &Paths) -> Result<(), Error> {
    match paths.irregular() {
        Some((path, what)) => Err(Error::Unverified(format!(
            "{} is {what}, and --resume writes only to the image's own regular files",
            path.display()
        ))),
        None => Ok(()),
    }
}

/// The map to resume from, with the hash of its file: `None` for a new
/// image. An image without a map
/// is refused, and so is a map that does not load: the image may hold
/// units that cannot be read again, and nothing says which.
fn existing_map(paths: &Paths) -> Result<Option<(Map, String)>, Error> {
    let loaded = std::fs::read(&paths.map)
        .map_err(LoadError::Io)
        .and_then(|bytes| Ok((Map::from_bytes(&bytes)?, manifest::sha256(&bytes))));
    match loaded {
        Ok(found) => Ok(Some(found)),
        Err(LoadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
            // A new image: none of its files may exist yet.
            match paths.existing().into_iter().next() {
                None => Ok(None),
                Some(path) if path == paths.image => Err(Error::ImageExists(path)),
                Some(path) => Err(Error::Orphaned(path)),
            }
        }
        Err(LoadError::Io(e)) => Err(e.into()),
        Err(LoadError::Invalid(why)) => Err(Error::MapUnusable {
            map: paths.map.clone(),
            why,
        }),
    }
}

fn map_geometry(g: storage::Geometry) -> map::Geometry {
    map::Geometry {
        cylinders: g.cylinders,
        heads: g.heads,
        sectors: g.sectors,
        first_sector: g.first_sector,
    }
}

fn storage_geometry(g: map::Geometry) -> storage::Geometry {
    storage::Geometry {
        cylinders: g.cylinders,
        heads: g.heads,
        sectors: g.sectors,
        first_sector: g.first_sector,
    }
}

/// The device as imaged by `geometry`, if one is given: read by CHS with
/// that geometry, which must fit within the drive's (or, if the client
/// does not report the drive's, the device's own). A drive whose medium
/// has no geometry (a floppy whose probe failed) can be read this way
/// too.
fn with_geometry(
    mut device: Descriptor,
    geometry: Option<storage::Geometry>,
) -> Result<Descriptor, Error> {
    let Some(g) = geometry else {
        return Ok(device);
    };
    let drive = device.drive_geometry();
    let Some(reported) = device.geometry.filter(|_| device.chs()).or(drive) else {
        return Err(Error::BadGeometry(
            "the device does not offer CHS addressing".to_string(),
        ));
    };
    if g.cylinders == 0 || g.heads == 0 || g.sectors == 0 {
        return Err(Error::BadGeometry(
            "cylinders, heads and sectors must each be at least 1".to_string(),
        ));
    }
    let (limit, whose) = match drive {
        Some(drive) => (drive, "the drive's"),
        None => (reported, "the device's"),
    };
    if g.cylinders > limit.cylinders || g.heads > limit.heads || g.sectors > limit.sectors {
        return Err(Error::BadGeometry(format!(
            "{} is larger than {whose} {}",
            describe_geometry(Some(map_geometry(g))),
            describe_geometry(Some(map_geometry(limit)))
        )));
    }
    device.geometry = Some(storage::Geometry {
        first_sector: reported.first_sector,
        ..g
    });
    device.unit_count = g.units();
    // Linear units follow the device's geometry, not this one.
    device.addressing = (device.addressing & !LINEAR) | CHS;
    Ok(device)
}

/// The geometry the device itself reported.
fn reported_geometry(source: &Source) -> Option<map::Geometry> {
    source.reported_geometry.or(source.geometry)
}

/// The map's record of a device: `d` as imaged, `reported` as listed, and
/// whether the operator gave the geometry.
fn source_of(
    d: &Descriptor,
    reported: &Descriptor,
    overridden: bool,
    client: &ClientInfo,
) -> Source {
    Source {
        device: d.device,
        label: d.label.clone(),
        kind: match d.kind {
            DiskKind::Removable => "removable".to_string(),
            DiskKind::Fixed => "fixed".to_string(),
            DiskKind::Unknown => "unknown".to_string(),
            DiskKind::Other(code) => format!("kind {code}"),
        },
        unit_size: d.unit_size,
        unit_count: d.unit_count,
        geometry: d.geometry.map(map_geometry),
        reported_geometry: overridden
            .then(|| reported.geometry.map(map_geometry))
            .flatten(),
        drive_geometry: reported.drive_geometry().map(map_geometry),
        bios_drive: d.bios_drive(),
        client_platform: client.platform.to_string(),
        client_version: client.version.clone(),
        host: map::Host::from_name(client.name.as_deref()),
        volumes: reported.volumes().map(|v| {
            v.serials
                .into_iter()
                .map(|s| (s != 0).then(|| storage::format_serial(s)))
                .collect()
        }),
        extended_partition: reported.volumes().is_some_and(|v| v.extended),
    }
}

/// For a strict resume, before anything is read or written: the server
/// must advertise the machine's name recorded in `map`, and the disk now
/// described by `now` must be of the same kind, in the same drive, with
/// the same volumes and extended partition; and `map` must have a
/// fingerprint to check the disk's contents against. A BIOS drive or
/// volumes the map records must still be reported; ones it does not
/// record (a client that never reported them) are not compared.
pub fn verify(map: &Map, now: &Source) -> Result<(), Error> {
    let was = &map.source;
    let unverified = |why: String| Err(Error::Unverified(why));
    verify_host(&was.host, now.host.name())?;
    if was.kind != now.kind {
        return unverified(format!(
            "the disk was {}, and device {} is now {}",
            was.kind, now.device, now.kind
        ));
    }
    // What was recorded must still be reported: a client that no longer
    // says cannot be checked. What was never recorded is not compared.
    match (was.bios_drive, now.bios_drive) {
        (Some(a), Some(b)) if a != b => {
            return unverified(format!(
                "the disk was in BIOS drive {a:02X}h, and device {} is now drive {b:02X}h",
                now.device
            ));
        }
        (Some(a), None) => {
            return unverified(format!(
                "the disk was in BIOS drive {a:02X}h, and device {} no longer reports its drive",
                now.device
            ));
        }
        _ => {}
    }
    let show = |v: &[Option<String>], extended: bool| {
        let mut text = v
            .iter()
            .map(|s| s.as_deref().unwrap_or("none"))
            .collect::<Vec<_>>()
            .join(", ");
        if extended {
            text.push_str(if v.is_empty() {
                "an extended partition"
            } else {
                ", and an extended partition"
            });
        }
        format!("[{text}]")
    };
    match (&was.volumes, &now.volumes) {
        (Some(a), Some(b)) if a != b || was.extended_partition != now.extended_partition => {
            return unverified(format!(
                "the disk's volumes were {}, and are now {}",
                show(a, was.extended_partition),
                show(b, now.extended_partition)
            ));
        }
        (Some(a), None) => {
            return unverified(format!(
                "the disk's volumes were {}, and device {} no longer reports its volumes",
                show(a, was.extended_partition),
                now.device
            ));
        }
        _ => {}
    }
    if map.fingerprint.is_empty() {
        return unverified(
            "the progress map has no fingerprint to check the disk's contents against".to_string(),
        );
    }
    Ok(())
}

/// For a strict resume: a server advertising `now` must be the machine
/// that `was` records.
pub fn verify_host(was: &map::Host, now: Option<&str>) -> Result<(), Error> {
    let why = match (was, now) {
        (map::Host::Advertised { name }, Some(now)) if name == now => return Ok(()),
        (map::Host::Unrecorded, _) => "the progress map does not record which machine was imaged \
             (it was made by a sprocket from before machine names were recorded)"
            .to_string(),
        (map::Host::Unknown, _) => "the server advertised no machine name when imaging started, \
             so the machine cannot be checked"
            .to_string(),
        (map::Host::Advertised { name }, None) => {
            format!("the image is of {name:?}, and the server advertises no machine name")
        }
        (map::Host::Advertised { name }, Some(now)) => {
            format!("the image is of {name:?}, and this server is {now:?}")
        }
    };
    Err(Error::Unverified(why))
}

fn describe_geometry(g: Option<map::Geometry>) -> String {
    match g {
        Some(g) => format!("{}/{}/{}", g.cylinders, g.heads, g.sectors),
        None => "none".to_string(),
    }
}

struct Capture<'o> {
    paths: Paths,
    options: &'o Options,
    map: Map,
    image: File,
    /// The device as imaged, with the operator's geometry if there is one.
    device: Descriptor,
    /// The operator's geometry.
    geometry: Option<storage::Geometry>,
    per_read: usize,
    /// Units read but not yet covered by a sync.
    pending: Vec<(u32, Entry)>,
    /// The map changed since it was saved.
    dirty: bool,
    last_sync: Instant,
    /// A response arrived since the last link restart.
    progressed: bool,
    log: Log,
    /// Recovery passes finished.
    passes: u32,
    /// Units the current recovery pass has still to reread, last first.
    queue: Vec<u32>,
    /// Units read from the disk in this run, which the planner may take
    /// from the image; units captured in an earlier run it reads again.
    /// Kept only while an allocated image is still to be planned, and
    /// emptied once it is.
    fresh: HashSet<u32>,
    #[cfg(test)]
    responses: usize,
}

impl<'o> Capture<'o> {
    fn start(
        session: &mut Session,
        paths: &Paths,
        existing: Option<Map>,
        options: &'o Options,
        confirm: &mut dyn FnMut(&Question) -> bool,
        events: &mut dyn FnMut(&Event),
    ) -> Result<Self, Error> {
        let reported = find_device(session, options.device)?;
        // A resumed image keeps the geometry it was started with.
        let started_with = existing
            .as_ref()
            .filter(|map| map.source.reported_geometry.is_some())
            .and_then(|map| map.source.geometry.map(storage_geometry));
        let geometry = options.geometry.or(started_with);
        let device = with_geometry(reported.clone(), geometry)?;
        let source = source_of(&device, &reported, geometry.is_some(), session.client());
        if device.unit_count == 0 {
            return Err(Error::Unreadable(
                "it reports no units (is there a disk in the drive?)".to_string(),
            ));
        }
        let per_read =
            storage::units_per_read(session.max_payload(), usize::from(device.unit_size));
        let per_read = match options.max_units {
            0 => per_read,
            n => per_read.min(n),
        };
        if per_read == 0 {
            return Err(Error::Unreadable(format!(
                "a {}-byte unit does not fit a {}-byte payload",
                device.unit_size,
                session.max_payload()
            )));
        }
        if !device.linear() && !device.chs() {
            return Err(Error::Unreadable(
                "it offers neither linear nor CHS addressing".to_string(),
            ));
        }
        let capacity = device.capacity();
        let (map, image, resumed) = match existing {
            Some(mut map) => {
                if map.source.geometry != source.geometry
                    && (geometry.is_some() || map.source.reported_geometry.is_some())
                {
                    return Err(Error::SourceChanged(format!(
                        "it was imaged by geometry {}, not {}",
                        describe_geometry(map.source.geometry),
                        describe_geometry(source.geometry)
                    )));
                }
                if map.source.unit_size != source.unit_size
                    || map.source.unit_count != source.unit_count
                {
                    return Err(Error::SourceChanged(format!(
                        "{} units of {} bytes, now {} of {}",
                        map.source.unit_count,
                        map.source.unit_size,
                        source.unit_count,
                        source.unit_size
                    )));
                }
                let mut open = OpenOptions::new();
                open.read(true).write(true);
                #[cfg(unix)]
                if options.strict {
                    use std::os::unix::fs::OpenOptionsExt;
                    open.custom_flags(libc::O_NOFOLLOW);
                }
                let image = open.open(&paths.image)?;
                map.trim_to(image.metadata()?.len());
                if let Some(mode) = options.mode.filter(|&m| m != map.mode) {
                    map.mode = mode;
                    map.plan = None;
                    if mode == Mode::Raw {
                        map.unskip();
                    }
                }
                (map, image, true)
            }
            None => {
                let image = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&paths.image)?;
                let mut map = Map::new(source.clone(), options.mode.unwrap_or(Mode::Raw));
                map.started = manifest::seconds(SystemTime::now());
                map.naming = options.naming.clone();
                (map, image, false)
            }
        };
        let mut capture = Self {
            paths: paths.clone(),
            options,
            map,
            image,
            device,
            geometry,
            per_read,
            pending: Vec::new(),
            dirty: true,
            last_sync: Instant::now(),
            progressed: false,
            log: Log::open(&paths.reads)?,
            passes: 0,
            queue: Vec::new(),
            fresh: HashSet::new(),
            #[cfg(test)]
            responses: 0,
        };
        if resumed {
            if options.strict {
                verify(&capture.map, &source)?;
            }
            capture.check_geometry(&source, confirm)?;
            capture.check_fingerprint(session, confirm)?;
            capture.check_plan(session, events)?;
        } else {
            capture.take_fingerprint(session, events)?;
        }
        // Only now, with the disk checked, may the image change: for a
        // strict resume, only through the image's own regular files.
        if options.strict {
            refuse_irregular(paths)?;
        }
        let len = capture.image.metadata()?.len();
        capture.image.set_len(capacity.max(len))?;
        capture.flush()?;
        events(&Event::Started {
            source: capture.map.source.clone(),
            resumed,
            counts: capture.map.counts(),
            units_per_read: per_read,
        });
        Ok(capture)
    }

    /// After a link restart: the client must still have the same disk.
    fn recheck(
        &mut self,
        session: &mut Session,
        confirm: &mut dyn FnMut(&Question) -> bool,
    ) -> Result<(), Error> {
        let reported = find_device(session, self.options.device)?;
        let device = with_geometry(reported.clone(), self.geometry)?;
        let source = source_of(
            &device,
            &reported,
            self.geometry.is_some(),
            session.client(),
        );
        if source.unit_size != self.map.source.unit_size
            || source.unit_count != self.map.source.unit_count
        {
            return Err(Error::SourceChanged(format!(
                "now {} units of {} bytes",
                source.unit_count, source.unit_size
            )));
        }
        if self.options.strict {
            verify(&self.map, &source)?;
        }
        self.check_geometry(&source, confirm)?;
        self.check_fingerprint(session, confirm)?;
        self.device = device;
        self.progressed = false;
        Ok(())
    }

    fn check_geometry(
        &mut self,
        source: &Source,
        confirm: &mut dyn FnMut(&Question) -> bool,
    ) -> Result<(), Error> {
        let (was, now) = (
            reported_geometry(&self.map.source),
            reported_geometry(source),
        );
        if was != now {
            self.ask(
                Question::GeometryChanged {
                    was: describe_geometry(was),
                    now: describe_geometry(now),
                },
                confirm,
            )?;
        }
        Ok(())
    }

    /// Read the fingerprint units again and compare their hashes.
    fn check_fingerprint(
        &mut self,
        session: &mut Session,
        confirm: &mut dyn FnMut(&Question) -> bool,
    ) -> Result<(), Error> {
        for print in self.map.fingerprint.clone() {
            let question = match self.read(session, print.unit, 1) {
                Ok(units) => match &units[0] {
                    Unit::Read { data, .. } if manifest::sha256(data) == print.sha256 => continue,
                    Unit::Read { .. } => Question::FingerprintDiffers { unit: print.unit },
                    Unit::Failed { class, code } => Question::FingerprintUnreadable {
                        unit: print.unit,
                        why: format!("{class}, code {code:#06x}"),
                    },
                },
                Err(session::Error::Client(e)) => Question::FingerprintUnreadable {
                    unit: print.unit,
                    why: e.to_string(),
                },
                Err(e @ session::Error::Link(_)) => Question::FingerprintUnreadable {
                    unit: print.unit,
                    why: e.to_string(),
                },
                Err(e) => return Err(e.into()),
            };
            self.ask(question, confirm)?;
            // Once the operator has accepted the disk, the rest of the
            // fingerprint cannot change that.
            return Ok(());
        }
        Ok(())
    }

    fn ask(
        &mut self,
        question: Question,
        confirm: &mut dyn FnMut(&Question) -> bool,
    ) -> Result<(), Error> {
        if self.options.strict {
            return Err(Error::Unverified(question.to_string()));
        }
        if !confirm(&question) {
            return Err(Error::Declined(question));
        }
        let now = manifest::iso8601(manifest::seconds(SystemTime::now()));
        self.map.confirmations.push(format!("{now}: {question}"));
        self.dirty = true;
        Ok(())
    }

    /// Read unit 0 and units spread across the disk first, recording their
    /// hashes so a resumed capture can tell it has the same disk. A unit
    /// that fails is left out.
    fn take_fingerprint(
        &mut self,
        session: &mut Session,
        events: &mut dyn FnMut(&Event),
    ) -> Result<(), Error> {
        let units = self.map.units();
        let mut chosen: Vec<u32> = (0..=SPREAD)
            .map(|k| (u64::from(units) * u64::from(k) / u64::from(SPREAD + 1)) as u32)
            .collect();
        chosen.dedup();
        for unit in chosen.into_iter().filter(|&u| u < units) {
            let result = self.read(session, unit, 1)?;
            if let Unit::Read { data, .. } = &result[0] {
                self.map.fingerprint.push(Print {
                    unit,
                    sha256: manifest::sha256(data),
                });
            }
            for (unit, code) in self.record(unit, &result)? {
                events(&Event::UnitFailed { unit, code });
            }
        }
        Ok(())
    }

    /// Read the missing units, then make the recovery passes. Returns why
    /// the link was lost, if it was.
    fn run(
        &mut self,
        session: &mut Session,
        events: &mut dyn FnMut(&Event),
    ) -> Result<Option<String>, Error> {
        if self.map.mode == Mode::Allocated
            && self.map.plan.is_none()
            && let Some(why) = self.plan(session, events)?
        {
            return Ok(Some(why));
        }
        let missing: Vec<(u32, u32)> = self.map.with_state(State::Missing).collect();
        for (start, end) in missing {
            let mut unit = start;
            while unit < end {
                let count = self.chunk(unit, end);
                match self.read(session, unit, count) {
                    Ok(units) => {
                        for (unit, code) in self.record(unit, &units)? {
                            events(&Event::UnitFailed { unit, code });
                        }
                        events(&Event::Progress {
                            counts: self.counts(),
                        });
                        self.responded()?;
                    }
                    Err(e @ session::Error::Link(link::Error::NoResponse { .. }))
                    | Err(e @ session::Error::Link(link::Error::SessionLost)) => {
                        return Ok(Some(e.to_string()));
                    }
                    Err(e) => {
                        self.finish()?;
                        return Err(e.into());
                    }
                }
                unit += count;
                if self.last_sync.elapsed() >= self.options.sync_every {
                    self.flush()?;
                }
            }
        }
        self.recover(session, events)
    }

    /// Allocated mode: read the partition table and FATs, capturing them
    /// as they are read, and skip the free clusters not yet read. Returns
    /// why the link was lost, if it was; what was read is kept, and the
    /// plan is made again from it.
    fn plan(
        &mut self,
        session: &mut Session,
        events: &mut dyn FnMut(&Event),
    ) -> Result<Option<String>, Error> {
        let partitioned = match self.device.kind {
            DiskKind::Fixed => true,
            DiskKind::Removable => false,
            _ => {
                self.finish()?;
                return Err(Error::NotAllocatable(
                    "the disk is neither fixed nor removable, so whether unit 0 holds a \
                     partition table or a boot sector is not known"
                        .to_string(),
                ));
            }
        };
        events(&Event::Planning);
        let disk = fat::Disk {
            units: self.map.units(),
            unit_size: self.device.unit_size,
            partitioned,
        };
        let mut planner = Planner {
            capture: self,
            session,
            events,
            relied: BTreeSet::new(),
        };
        let planned = fat::plan(&mut planner, disk);
        let relied = std::mem::take(&mut planner.relied);
        let plan = match planned {
            Ok(plan) => plan,
            Err(fat::Error::Read(Stop::Lost(why))) => return Ok(Some(why)),
            Err(fat::Error::Read(Stop::Failed(e))) => return Err(e),
            Err(fat::Error::Refused(why)) => {
                self.finish()?;
                return Err(Error::NotAllocatable(why));
            }
        };
        // The map must hold every unit read before it is told what to skip.
        self.flush()?;
        let checks = self.checks(&relied)?;
        let before = self.map.counts().skipped;
        self.map.skip(&plan.skip);
        self.map.plan = Some(map::Plan {
            volumes: plan.volumes.clone(),
            checks,
        });
        // Planned: what was read in this run no longer matters.
        self.fresh = HashSet::new();
        self.dirty = true;
        self.flush()?;
        events(&Event::Planned {
            volumes: plan.volumes,
            skipped: self.map.counts().skipped - before,
        });
        Ok(None)
    }

    /// The hashes of the runs of consecutive units the plan relied on,
    /// as the image holds them (the same bytes the planner was given).
    fn checks(&mut self, relied: &BTreeSet<u32>) -> Result<Vec<map::Check>, Error> {
        let mut checks: Vec<map::Check> = Vec::new();
        let mut run: Option<(u32, u32, Vec<u8>)> = None;
        for &unit in relied {
            let data = self.read_unit(unit)?;
            match run.as_mut() {
                Some((_, end, bytes)) if *end == unit => {
                    bytes.extend(data);
                    *end += 1;
                }
                _ => {
                    if let Some((start, end, bytes)) = run.take() {
                        checks.push(map::Check {
                            start,
                            end,
                            sha256: manifest::sha256(&bytes),
                        });
                    }
                    run = Some((unit, unit + 1, data));
                }
            }
        }
        if let Some((start, end, bytes)) = run {
            checks.push(map::Check {
                start,
                end,
                sha256: manifest::sha256(&bytes),
            });
        }
        Ok(checks)
    }

    /// Resuming an allocated image already planned: read every unit its
    /// plan relied on again, from the disk, and refuse to go on if any
    /// differs or does not read cleanly. Nothing is written before.
    fn check_plan(
        &mut self,
        session: &mut Session,
        events: &mut dyn FnMut(&Event),
    ) -> Result<(), Error> {
        let Some(plan) = self
            .map
            .plan
            .clone()
            .filter(|_| self.map.mode == Mode::Allocated)
        else {
            return Ok(());
        };
        let units = plan.checks.iter().map(|c| u64::from(c.end - c.start)).sum();
        events(&Event::CheckingPlan { units });
        for check in &plan.checks {
            let mut data = Vec::new();
            let mut unit = check.start;
            while unit < check.end {
                let n = self.chunk(unit, check.end);
                let read = self.read(session, unit, n)?;
                for (i, u) in read.into_iter().enumerate() {
                    match u {
                        Unit::Read { data: d, code: 0 } => data.extend(d),
                        _ => {
                            return Err(Error::PlanChanged(format!(
                                "unit {}, which the allocated image's plan relied on, could \
                                 not be read cleanly to check that it is unchanged",
                                unit + i as u32
                            )));
                        }
                    }
                }
                unit += n;
            }
            if manifest::sha256(&data) != check.sha256 {
                return Err(Error::PlanChanged(format!(
                    "units {}..{} (partition tables, boot sectors or FATs) have changed since \
                     the image's free clusters were found",
                    check.start, check.end
                )));
            }
        }
        Ok(())
    }

    /// Why an allocated image's plan no longer holds, if it does not:
    /// a unit it relied on is no longer captured cleanly in the map (a
    /// reread found it suspect or conflicting), or the image no longer
    /// holds the bytes it relied on. Recovery passes never reread such
    /// units, so this guards against any path that would change them.
    fn plan_broken(&mut self) -> Result<Option<String>, Error> {
        let Some(plan) = self
            .map
            .plan
            .clone()
            .filter(|_| self.map.mode == Mode::Allocated)
        else {
            return Ok(None);
        };
        for check in &plan.checks {
            let mut data = Vec::new();
            for unit in check.start..check.end {
                if !trusted(&self.map.get(unit)) {
                    return Ok(Some(format!(
                        "unit {unit}, which the allocated image's plan relied on, is no longer \
                         known to have read cleanly"
                    )));
                }
                data.extend(self.read_unit(unit)?);
            }
            if manifest::sha256(&data) != check.sha256 {
                return Ok(Some(format!(
                    "the image no longer holds what the allocated image's plan relied on at \
                     units {}..{}",
                    check.start, check.end
                )));
            }
        }
        Ok(None)
    }

    /// An allocated image still to be planned: the units read are noted in
    /// `fresh` until it is.
    fn planning(&self) -> bool {
        self.map.mode == Mode::Allocated && self.map.plan.is_none()
    }

    /// What is known of a unit, counting those read but not yet synced.
    fn entry(&self, unit: u32) -> Entry {
        match self.pending.iter().rev().find(|(u, _)| *u == unit) {
            Some(&(_, entry)) => entry,
            None => self.map.get(unit),
        }
    }

    /// Recovery passes, each rereading the units that need it one at a
    /// time. Returns why the link was lost, if it was; the pass then
    /// carries on where it stopped.
    fn recover(
        &mut self,
        session: &mut Session,
        events: &mut dyn FnMut(&Event),
    ) -> Result<Option<String>, Error> {
        while self.passes < self.options.recover {
            if self.queue.is_empty() {
                // The map must show what the last pass found.
                self.flush()?;
                self.queue = self.needing_recovery();
                if self.queue.is_empty() {
                    break;
                }
                events(&Event::Recovering {
                    pass: self.passes + 1,
                    units: self.queue.len(),
                });
                self.queue.reverse();
            }
            while let Some(&unit) = self.queue.last() {
                match self.read(session, unit, 1) {
                    Ok(units) => {
                        self.reread(unit, &units[0], events)?;
                        events(&Event::Progress {
                            counts: self.counts(),
                        });
                        self.responded()?;
                    }
                    Err(e @ session::Error::Link(link::Error::NoResponse { .. }))
                    | Err(e @ session::Error::Link(link::Error::SessionLost)) => {
                        return Ok(Some(e.to_string()));
                    }
                    Err(e) => {
                        self.finish()?;
                        return Err(e.into());
                    }
                }
                self.queue.pop();
                if self.last_sync.elapsed() >= self.options.sync_every {
                    self.flush()?;
                }
            }
            self.passes += 1;
        }
        Ok(None)
    }

    /// Units a recovery pass rereads: failed, suspect and conflicting.
    fn needing_recovery(&self) -> Vec<u32> {
        self.map
            .ranges()
            .iter()
            .filter(|r| r.entry.needs_recovery())
            .flat_map(|r| r.start..r.end)
            .collect()
    }

    /// Record a recovery pass's reread of `unit`.
    fn reread(
        &mut self,
        unit: u32,
        result: &Unit,
        events: &mut dyn FnMut(&Event),
    ) -> Result<(), Error> {
        self.progressed = true;
        let before = self.map.get(unit);
        let mut after = Entry {
            attempts: before.attempts + 1,
            retries: self.options.retries,
            ..before
        };
        match (before.state, result) {
            (State::Failed, Unit::Failed { code, .. }) => {
                events(&Event::UnitFailed { unit, code: *code });
                after.code = *code;
            }
            (_, Unit::Failed { code, .. }) => {
                // Still captured, with the data read before and its status;
                // the failure is recorded beside them.
                events(&Event::RereadFailed { unit, code: *code });
                after.reread_failures += 1;
                after.reread_code = *code;
            }
            (State::Failed, Unit::Read { code, data }) => {
                events(&Event::Recovered { unit });
                self.write_unit(unit, data)?;
                self.pending.push((
                    unit,
                    Entry {
                        state: State::Captured,
                        code: *code,
                        ..after
                    },
                ));
                return Ok(());
            }
            (_, Unit::Read { code, data }) => {
                let held = self.read_unit(unit)?;
                after.code = *code;
                if !before.conflict && *data == held {
                    // The same again: suspect only if the client still
                    // says so.
                } else {
                    if !before.conflict {
                        events(&Event::Conflict { unit });
                        self.log.append(reads::Read {
                            unit,
                            sha256: manifest::sha256(&held),
                            time: None,
                            attempt: before.attempts,
                            retries: before.retries,
                            code: before.code,
                            data: held.clone(),
                        })?;
                    }
                    self.log.append(reads::Read {
                        unit,
                        sha256: manifest::sha256(data),
                        time: Some(manifest::iso8601(manifest::seconds(SystemTime::now()))),
                        attempt: after.attempts,
                        retries: after.retries,
                        code: *code,
                        data: data.clone(),
                    })?;
                    after.conflict = true;
                    let chosen = reads::choose(self.log.reads(unit))
                        .map(|r| r.data.clone())
                        .unwrap_or(held.clone());
                    if chosen != held {
                        self.write_unit(unit, &chosen)?;
                        self.pending.push((unit, after));
                        return Ok(());
                    }
                }
            }
        }
        self.map.set(unit, unit + 1, after);
        self.dirty = true;
        Ok(())
    }

    fn write_unit(&mut self, unit: u32, data: &[u8]) -> io::Result<()> {
        self.image.seek(SeekFrom::Start(
            u64::from(unit) * u64::from(self.device.unit_size),
        ))?;
        self.image.write_all(data)
    }

    /// The unit as the image holds it.
    fn read_unit(&mut self, unit: u32) -> io::Result<Vec<u8>> {
        let mut data = vec![0; usize::from(self.device.unit_size)];
        self.image.seek(SeekFrom::Start(
            u64::from(unit) * u64::from(self.device.unit_size),
        ))?;
        self.image.read_exact(&mut data)?;
        Ok(data)
    }

    /// Count a response, for tests that stop after so many.
    fn responded(&mut self) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.responses += 1;
            if self.options.halt_after == Some(self.responses) {
                return Err(Error::Halted);
            }
        }
        Ok(())
    }

    /// Units to ask for at `unit`: as many as fit a response, stopping at
    /// `end` and, for CHS, at the end of the track.
    fn chunk(&self, unit: u32, end: u32) -> u32 {
        let mut count = (self.per_read as u32).min(end - unit);
        if !self.device.linear()
            && let Some(g) = self.device.geometry
        {
            let sectors = u32::from(g.sectors);
            let track_end = (unit / sectors + 1) * sectors;
            count = count.min(track_end - unit);
        }
        count
    }

    fn read(
        &self,
        session: &mut Session,
        unit: u32,
        count: u32,
    ) -> Result<Vec<Unit>, session::Error> {
        let address = if self.device.linear() {
            Address::Linear(unit)
        } else {
            self.device
                .geometry
                .and_then(|g| g.chs(unit))
                .ok_or_else(|| {
                    session::Error::Protocol(format!("unit {unit} has no CHS address"))
                })?
        };
        let request = ReadRequest {
            device: self.device.device,
            address,
            count: count as u8,
            retries: self.options.retries,
        };
        session.storage_read(&request, self.device.unit_size)
    }

    /// Write what a response read from `first` on: data into the image,
    /// pending a sync; failures straight into the map. Returns the units
    /// that failed, with their codes.
    fn record(&mut self, first: u32, units: &[Unit]) -> Result<Vec<(u32, u16)>, Error> {
        let mut failed = Vec::new();
        self.progressed = true;
        for (i, result) in units.iter().enumerate() {
            let unit = first + i as u32;
            if self.planning() {
                self.fresh.insert(unit);
            }
            #[cfg(test)]
            if !self.planning() {
                UNTRACKED_PEAK.with(|p| p.set(p.get().max(self.fresh.len())));
            }
            let before = self.map.get(unit);
            let attempts = before.attempts + 1;
            match result {
                Unit::Read { code, data } => {
                    self.write_unit(unit, data)?;
                    self.pending.push((
                        unit,
                        Entry {
                            state: State::Captured,
                            attempts,
                            retries: self.options.retries,
                            code: *code,
                            conflict: before.conflict,
                            ..Entry::MISSING
                        },
                    ));
                }
                Unit::Failed { code, .. } => {
                    failed.push((unit, *code));
                    self.map.set(
                        unit,
                        unit + 1,
                        Entry {
                            state: State::Failed,
                            attempts,
                            retries: self.options.retries,
                            code: *code,
                            ..Entry::MISSING
                        },
                    );
                    self.dirty = true;
                }
            }
        }
        Ok(failed)
    }

    /// Counts as they will be once pending units are synced.
    fn counts(&self) -> Counts {
        if self.pending.is_empty() {
            return self.map.counts();
        }
        let mut map = self.map.clone();
        for &(unit, entry) in &self.pending {
            map.set(unit, unit + 1, entry);
        }
        map.counts()
    }

    /// Sync the image, then mark the units it covers as captured and save
    /// the map.
    fn flush(&mut self) -> Result<(), Error> {
        if !self.pending.is_empty() {
            self.image.sync_data()?;
            for (unit, entry) in std::mem::take(&mut self.pending) {
                self.map.set(unit, unit + 1, entry);
            }
            self.dirty = true;
        }
        if self.dirty {
            self.map.save(&self.paths.map)?;
            self.dirty = false;
        }
        self.last_sync = Instant::now();
        Ok(())
    }

    /// Flush, write the manifest, and summarize. An allocated image whose
    /// plan no longer holds has it dropped first, and is not summarized.
    fn finish(&mut self) -> Result<Summary, Error> {
        self.flush()?;
        if let Some(why) = self.plan_broken()? {
            self.map.unskip();
            self.map.plan = None;
            self.dirty = true;
            self.flush()?;
            Manifest::build(&self.map, &self.paths.image, SystemTime::now())?
                .save(&self.paths.manifest)?;
            return Err(Error::PlanDropped(why));
        }
        Manifest::build(&self.map, &self.paths.image, SystemTime::now())?
            .save(&self.paths.manifest)?;
        Ok(Summary {
            paths: self.paths.clone(),
            counts: self.map.counts(),
            complete: self.map.complete(),
            mode: self.map.mode,
            unit_size: self.map.source.unit_size,
        })
    }
}

#[cfg(test)]
thread_local! {
    /// The most units held in `Capture::fresh` when a unit was read with
    /// no plan to make: always none.
    static UNTRACKED_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a captured unit's data can be relied on to plan: read without
/// a warning, never reread differently, and no reread of it failed.
fn trusted(entry: &Entry) -> bool {
    entry.state == State::Captured
        && entry.code == 0
        && !entry.conflict
        && entry.reread_failures == 0
}

/// Why the planner's reads stopped.
enum Stop {
    /// The link was lost: why.
    Lost(String),
    Failed(Error),
}

/// Reads for the planner: units already captured from the image, missing
/// ones from the disk (capturing them), and failed ones as unreadable.
struct Planner<'a, 'o, 's> {
    capture: &'a mut Capture<'o>,
    session: &'a mut Session<'s>,
    events: &'a mut dyn FnMut(&Event),
    /// The units given to the planner as bytes it may rely on: read
    /// cleanly in this run, or captured cleanly before and read again the
    /// same. What it asked for and got as unreadable is not among them.
    relied: BTreeSet<u32>,
}

impl Planner<'_, '_, '_> {
    /// Read again units `start..end`, captured cleanly in an earlier run,
    /// and compare them with the image: the disk may have changed since.
    /// A unit that does not read cleanly now is not relied on; one that
    /// reads differently stops the plan.
    fn reread(&mut self, start: u32, end: u32) -> Result<Vec<Option<Vec<u8>>>, Stop> {
        let c = &mut *self.capture;
        let n = c.chunk(start, end);
        let read = match c.read(self.session, start, n) {
            Ok(read) => read,
            Err(e @ session::Error::Link(link::Error::NoResponse { .. }))
            | Err(e @ session::Error::Link(link::Error::SessionLost)) => {
                return Err(Stop::Lost(e.to_string()));
            }
            Err(e) => {
                c.finish().map_err(Stop::Failed)?;
                return Err(Stop::Failed(e.into()));
            }
        };
        c.responded().map_err(Stop::Failed)?;
        let mut out = Vec::with_capacity(read.len());
        for (i, u) in read.into_iter().enumerate() {
            let unit = start + i as u32;
            match u {
                Unit::Read { data, code: 0 } => {
                    if data != c.read_unit(unit).map_err(|e| Stop::Failed(e.into()))? {
                        c.finish().map_err(Stop::Failed)?;
                        return Err(Stop::Failed(Error::PlanChanged(format!(
                            "unit {unit} reads differently from when it was captured in an \
                             earlier run: the disk has changed"
                        ))));
                    }
                    c.fresh.insert(unit);
                    out.push(Some(data));
                }
                _ => out.push(None),
            }
        }
        Ok(out)
    }
}

impl fat::Reader for Planner<'_, '_, '_> {
    type Error = Stop;

    fn read(&mut self, start: u32, count: u32) -> Result<Vec<Option<Vec<u8>>>, Stop> {
        let end = start.saturating_add(count);
        let units = self.capture.map.units();
        let mut out = Vec::with_capacity(count as usize);
        let mut unit = start;
        while unit < end {
            let c = &mut *self.capture;
            if unit >= units {
                out.push(None);
                unit += 1;
                continue;
            }
            let entry = c.entry(unit);
            match entry.state {
                State::Captured if trusted(&entry) && c.fresh.contains(&unit) => {
                    out.push(Some(c.read_unit(unit).map_err(|e| Stop::Failed(e.into()))?));
                    unit += 1;
                    continue;
                }
                State::Captured if trusted(&entry) => {
                    let mut last = unit + 1;
                    while last < end.min(units)
                        && trusted(&c.entry(last))
                        && !c.fresh.contains(&last)
                    {
                        last += 1;
                    }
                    let read = self.reread(unit, last)?;
                    unit += read.len() as u32;
                    out.extend(read);
                    continue;
                }
                State::Missing => {}
                // Failed, read with a warning, reread differently or with a
                // failure, or skipped: nothing the plan can rely on.
                _ => {
                    out.push(None);
                    unit += 1;
                    continue;
                }
            }
            let mut last = unit + 1;
            while last < end.min(units) && c.entry(last).state == State::Missing {
                last += 1;
            }
            let n = c.chunk(unit, last);
            match c.read(self.session, unit, n) {
                Ok(read) => {
                    for (unit, code) in c.record(unit, &read).map_err(Stop::Failed)? {
                        (self.events)(&Event::UnitFailed { unit, code });
                    }
                    // Data read with a warning (such as ECC-corrected) is
                    // kept in the image as suspect, but not relied on.
                    out.extend(read.into_iter().map(|u| match u {
                        Unit::Read { data, code: 0 } => Some(data),
                        Unit::Read { .. } | Unit::Failed { .. } => None,
                    }));
                    (self.events)(&Event::Progress { counts: c.counts() });
                    c.responded().map_err(Stop::Failed)?;
                }
                Err(e @ session::Error::Link(link::Error::NoResponse { .. }))
                | Err(e @ session::Error::Link(link::Error::SessionLost)) => {
                    return Err(Stop::Lost(e.to_string()));
                }
                Err(e) => {
                    c.finish().map_err(Stop::Failed)?;
                    return Err(Stop::Failed(e.into()));
                }
            }
            unit += n;
            if c.last_sync.elapsed() >= c.options.sync_every {
                c.flush().map_err(Stop::Failed)?;
            }
        }
        self.relied.extend(
            out.iter()
                .enumerate()
                .filter(|(_, u)| u.is_some())
                .map(|(i, _)| start + i as u32),
        );
        Ok(out)
    }
}

fn find_device(session: &mut Session, device: u8) -> Result<Descriptor, Error> {
    if !session.has_storage() {
        return Err(Error::NoStorage);
    }
    session
        .storage_list()?
        .into_iter()
        .find(|d| d.device == device)
        .ok_or(Error::NoDevice(device))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use super::*;
    use crate::files::Root;
    use crate::native::disk::memory::Fault;
    use crate::native::disk::{Disk, MemoryDisk};
    use crate::native::server;
    use crate::native::storage::{Geometry, Volumes};
    use crate::transport::{MemoryTransport, memory_pair};

    /// A server offering `disk` on the far end of the returned transport,
    /// until the transport is dropped.
    fn serve(disk: Arc<MemoryDisk>, max_payload: usize) -> (MemoryTransport, JoinHandle<()>) {
        serve_named(disk, max_payload, None)
    }

    /// As `serve`, advertising a machine name.
    fn serve_named(
        disk: Arc<MemoryDisk>,
        max_payload: usize,
        name: Option<&str>,
    ) -> (MemoryTransport, JoinHandle<()>) {
        let name = name.map(str::to_string);
        let (ours, mut theirs) = memory_pair();
        let handle = thread::spawn(move || {
            let tmp = tempfile::tempdir().unwrap();
            let root = Root::new(tmp.path()).unwrap();
            let options = server::Options {
                max_payload,
                disks: vec![disk as Arc<dyn Disk>],
                name,
                ..server::Options::default()
            };
            let _ = server::run(&mut theirs, &root, &options, &mut |_| {});
        });
        (ours, handle)
    }

    fn options() -> Options {
        Options {
            sync_every: Duration::ZERO,
            session: session::Options {
                wait: Duration::from_secs(3),
                hello_interval: Duration::from_millis(100),
                quiet: Duration::from_millis(10),
                response_timeout: Some(Duration::from_millis(500)),
                storage_timeout: Duration::from_millis(500),
                ..session::Options::default()
            },
            ..Options::default()
        }
    }

    /// Run a capture of `disk` into `image` and stop the server.
    fn run(
        disk: &Arc<MemoryDisk>,
        image: &Path,
        options: &Options,
        confirm: &mut dyn FnMut(&Question) -> bool,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        let (mut link, server) = serve(disk.clone(), 4090);
        let mut events = Vec::new();
        let result = capture(&mut link, image, options, confirm, &mut |e| {
            events.push(e.clone())
        });
        drop(link);
        server.join().unwrap();
        (result, events)
    }

    /// As `run`, with the server advertising `name`.
    fn run_named(
        disk: &Arc<MemoryDisk>,
        image: &Path,
        options: &Options,
        name: Option<&str>,
    ) -> (Result<Summary, Error>, Vec<Event>) {
        let (mut link, server) = serve_named(disk.clone(), 4090, name);
        let mut events = Vec::new();
        let result = capture(&mut link, image, options, &mut never, &mut |e| {
            events.push(e.clone())
        });
        drop(link);
        server.join().unwrap();
        (result, events)
    }

    /// Every file of an image, as it is now.
    fn snapshot(image: &Path) -> Vec<Option<Vec<u8>>> {
        Paths::new(image)
            .all()
            .iter()
            .map(|p| fs::read(p).ok())
            .collect()
    }

    fn strict() -> Options {
        Options {
            strict: true,
            recover: 1,
            ..options()
        }
    }

    /// An image of `disk` interrupted part way, by a server named `name`.
    fn interrupted(disk: &Arc<MemoryDisk>, image: &Path, name: Option<&str>) {
        let crashing = Options {
            halt_after: Some(3),
            ..options()
        };
        let (result, _) = run_named(disk, image, &crashing, name);
        assert!(matches!(result, Err(Error::Halted)), "{result:?}");
    }

    fn never(q: &Question) -> bool {
        panic!("unexpected question: {q}")
    }

    fn sorted(mut v: Vec<u32>) -> Vec<u32> {
        v.sort_unstable();
        v
    }

    #[test]
    fn a_disk_is_captured_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(200, 512, None));
        let (result, events) = run(&disk, &image, &options(), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(summary.counts.captured, 200);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        // Every unit read exactly once, the fingerprint included.
        assert_eq!(sorted(disk.reads()), (0..200).collect::<Vec<_>>());
        let Event::Started {
            resumed,
            units_per_read,
            ..
        } = &events[0]
        else {
            panic!("{events:?}")
        };
        assert_eq!((*resumed, *units_per_read), (false, 7));

        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.fingerprint.len(), 8);
        assert_eq!(map.fingerprint[1].unit, 25);
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["status"], "complete");
        assert_eq!(json["sha256"], manifest::sha256(&disk.image()));
        assert_eq!(json["source"]["bios_drive"], 0x80);
    }

    #[test]
    fn identity_and_naming_are_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("miles-disc-80mb-games.img");
        let disk = Arc::new(MemoryDisk::new(50, 512, None).with_volumes(Volumes {
            serials: vec![0x1A2B_3C4D, 0],
            extended: true,
        }));
        let naming = map::Naming {
            machine: "miles".to_string(),
            machine_from: map::Origin::Advertised,
            format: "80mb".to_string(),
            serial: None,
            serial_from: None,
            description: Some("games".to_string()),
        };
        let fresh = Options {
            naming: Some(naming.clone()),
            new_only: true,
            ..options()
        };
        let (mut link, server) = serve_named(disk.clone(), 4090, Some("miles"));
        let summary = capture(&mut link, &image, &fresh, &mut never, &mut |_| {}).unwrap();
        drop(link);
        server.join().unwrap();
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.source.host, map::Host::from_name(Some("miles")));
        assert_eq!(
            map.source.volumes,
            Some(vec![Some("1A2B-3C4D".to_string()), None])
        );
        assert!(map.source.extended_partition);
        assert_eq!(map.naming.as_ref(), Some(&naming));
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["source"]["host"]["identity"], "advertised");
        assert_eq!(json["source"]["host"]["name"], "miles");
        assert_eq!(json["source"]["volumes"][0], "1A2B-3C4D");
        assert_eq!(json["source"]["extended_partition"], true);
        assert_eq!(json["naming"]["description"], "games");
        assert_eq!(json["naming"]["machine_from"], "advertised");

        // Asked for a new image, an existing one is neither resumed nor
        // overwritten, map or no map.
        let (result, _) = run(&disk, &image, &fresh, &mut never);
        assert!(matches!(result, Err(Error::NotNew(_))), "{result:?}");
        fs::remove_file(&summary.paths.map).unwrap();
        let (result, _) = run(&disk, &image, &fresh, &mut never);
        assert!(matches!(result, Err(Error::NotNew(_))), "{result:?}");

        // A server without a name is recorded as unknown.
        let other = tmp.path().join("other.img");
        let (result, _) = run(&disk, &other, &options(), &mut never);
        let map = Map::load(&result.unwrap().paths.map).unwrap();
        assert_eq!(map.source.host, map::Host::Unknown);
        assert_eq!(map.naming, None);
    }

    #[test]
    fn failed_and_suspect_units_are_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        disk.fault(
            50,
            Fault::Fail {
                code: 0x10,
                times: 100,
            },
        );
        disk.fault(60, Fault::Suspect(0x11));
        let (result, events) = run(&disk, &image, &options(), &mut never);
        let summary = result.unwrap();
        assert!(!summary.complete);
        assert_eq!((summary.counts.failed, summary.counts.suspect), (1, 1));
        assert!(events.contains(&Event::UnitFailed {
            unit: 50,
            code: 0x10
        }));
        // The failed unit reads as zeros; the rest is the disk.
        let mut expected = disk.image();
        expected[50 * 512..51 * 512].fill(0);
        assert_eq!(fs::read(&image).unwrap(), expected);
        // One attempt and three retries, as asked.
        assert_eq!(disk.reads().iter().filter(|&&u| u == 50).count(), 4);
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.get(50).state, State::Failed);
        assert_eq!((map.get(50).attempts, map.get(50).retries), (1, 3));
        assert!(map.get(60).suspect());
        // Unit 50 is a fingerprint unit; failing, it is left out.
        assert!(map.fingerprint.iter().all(|p| p.unit != 50));
        assert_eq!(map.fingerprint.len(), 7);
    }

    #[test]
    fn a_crashed_host_resumes_without_rereading() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(300, 512, None));
        let crashing = Options {
            halt_after: Some(10),
            ..options()
        };
        let (result, _) = run(&disk, &image, &crashing, &mut never);
        assert!(matches!(result, Err(Error::Halted)));
        let map = Map::load(&Paths::new(&image).map).unwrap();
        let captured: Vec<u32> = map
            .with_state(State::Captured)
            .flat_map(|(start, end)| start..end)
            .collect();
        // The fingerprint and the responses synced before the crash, but
        // not the last response, which was never synced.
        assert!(captured.len() > 8 && captured.len() < 8 + 10 * 7);
        let read_before = disk.reads().len();

        let (result, events) = run(&disk, &image, &options(), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        assert!(matches!(events[0], Event::Started { resumed: true, .. }));
        let again: Vec<u32> = disk.reads()[read_before..].to_vec();
        let prints: Vec<u32> = map.fingerprint.iter().map(|p| p.unit).collect();
        for unit in &again {
            assert!(
                !captured.contains(unit) || prints.contains(unit),
                "captured unit {unit} was read again"
            );
        }
        // Every unit was read at least once over the two runs.
        let mut all = sorted(disk.reads());
        all.dedup();
        assert_eq!(all, (0..300).collect::<Vec<_>>());
    }

    #[test]
    fn a_lost_response_restarts_the_link() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        // Longer than every retransmission of a 100 ms storage timeout.
        disk.fault(40, Fault::Slow(Duration::from_millis(1500)));
        let mut opts = options();
        opts.session.response_timeout = Some(Duration::from_millis(100));
        opts.session.storage_timeout = Duration::from_millis(100);
        let (result, events) = run(&disk, &image, &opts, &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::LinkLost(_)))
                .count(),
            1
        );
    }

    #[test]
    fn a_different_disk_needs_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let first = Arc::new(MemoryDisk::new(100, 512, None));
        let crashing = Options {
            halt_after: Some(2),
            ..options()
        };
        assert!(run(&first, &image, &crashing, &mut never).0.is_err());

        let other = Arc::new(MemoryDisk::new(100, 512, None).with_seed(1000));
        let mut asked = Vec::new();
        let (result, _) = run(&other, &image, &options(), &mut |q| {
            asked.push(q.clone());
            false
        });
        assert!(matches!(result, Err(Error::Declined(_))));
        assert_eq!(asked, [Question::FingerprintDiffers { unit: 0 }]);

        // Accepting it continues, and the manifest records the choice.
        let (result, _) = run(&other, &image, &options(), &mut |_| true);
        let summary = result.unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        let confirmations = json["confirmations"].as_array().unwrap();
        assert_eq!(confirmations.len(), 1);
        assert!(
            confirmations[0]
                .as_str()
                .unwrap()
                .contains("unit 0 differs")
        );
    }

    #[test]
    fn an_unreadable_fingerprint_unit_is_unverified() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        let crashing = Options {
            halt_after: Some(2),
            ..options()
        };
        assert!(run(&disk, &image, &crashing, &mut never).0.is_err());
        disk.fault(
            0,
            Fault::Fail {
                code: 0x80,
                times: 100,
            },
        );
        let mut asked = Vec::new();
        let (result, _) = run(&disk, &image, &options(), &mut |q| {
            asked.push(q.clone());
            false
        });
        assert!(matches!(result, Err(Error::Declined(_))));
        assert!(matches!(
            asked[..],
            [Question::FingerprintUnreadable { unit: 0, .. }]
        ));
    }

    #[test]
    fn a_resized_disk_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let crashing = Options {
            halt_after: Some(1),
            ..options()
        };
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        assert!(run(&disk, &image, &crashing, &mut never).0.is_err());
        let bigger = Arc::new(MemoryDisk::new(101, 512, None));
        let (result, _) = run(&bigger, &image, &options(), &mut never);
        assert!(matches!(result, Err(Error::SourceChanged(_))), "{result:?}");
    }

    #[test]
    fn an_image_without_a_map_is_not_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        fs::write(&image, b"precious").unwrap();
        let disk = Arc::new(MemoryDisk::new(10, 512, None));
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(matches!(result, Err(Error::ImageExists(_))));
        assert_eq!(fs::read(&image).unwrap(), b"precious");
        assert!(disk.reads().is_empty());
    }

    #[test]
    fn a_new_image_never_reuses_files_left_behind() {
        let disk = Arc::new(MemoryDisk::new(10, 512, None));
        let fresh = Options {
            new_only: true,
            ..options()
        };
        let suffixes = ["", ".map", ".json", ".reads", ".map.tmp", ".json.tmp"];
        for suffix in suffixes {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("disk.img");
            let left = tmp.path().join(format!("disk.img{suffix}"));
            fs::write(&left, b"precious").unwrap();
            for options in [&fresh, &options()] {
                let (result, _) = run(&disk, &image, options, &mut never);
                let ok = match (suffix, options.new_only, &result) {
                    (_, true, Err(Error::NotNew(p))) => *p == left,
                    ("", false, Err(Error::ImageExists(p))) => *p == left,
                    // A map that is not a map is refused as before.
                    (".map", false, Err(Error::MapUnusable { .. })) => true,
                    (_, false, Err(Error::Orphaned(p))) => *p == left,
                    _ => false,
                };
                assert!(ok, "{suffix} new_only={}: {result:?}", options.new_only);
                // Nothing was written, replaced or appended.
                assert_eq!(fs::read(&left).unwrap(), b"precious");
                let names = fs::read_dir(tmp.path()).unwrap().count();
                assert_eq!(names, 1, "{suffix}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_image_is_not_written_through_a_dangling_link() {
        let disk = Arc::new(MemoryDisk::new(10, 512, None));
        for suffix in ["", ".map", ".json", ".reads"] {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("disk.img");
            let target = tmp.path().join("elsewhere");
            let link = tmp.path().join(format!("disk.img{suffix}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            for new_only in [true, false] {
                let options = Options {
                    new_only,
                    ..options()
                };
                let (result, _) = run(&disk, &image, &options, &mut never);
                assert!(result.is_err(), "{suffix} new_only={new_only}");
                assert!(!target.exists(), "{suffix} new_only={new_only}");
            }
        }
    }

    #[test]
    fn an_explicit_resume_still_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        let crashing = Options {
            halt_after: Some(3),
            ..options()
        };
        assert!(run(&disk, &image, &crashing, &mut never).0.is_err());
        // Its own manifest and reread log beside it are no obstacle.
        fs::write(tmp.path().join("disk.img.json"), b"{}").unwrap();
        fs::write(tmp.path().join("disk.img.reads"), b"").unwrap();
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(result.unwrap().complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        // But --ask never resumes it.
        let fresh = Options {
            new_only: true,
            ..options()
        };
        let (result, _) = run(&disk, &image, &fresh, &mut never);
        assert!(matches!(result, Err(Error::NotNew(_))), "{result:?}");
    }

    #[test]
    fn a_strict_resume_reads_only_what_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        disk.fault(
            60,
            Fault::Fail {
                code: 0x8000,
                times: 4,
            },
        );
        interrupted(&disk, &image, Some("miles"));
        let map = Map::load(&Paths::new(&image).map).unwrap();
        let captured: Vec<u32> = map
            .with_state(State::Captured)
            .flat_map(|(start, end)| start..end)
            .collect();
        let prints: Vec<u32> = map.fingerprint.iter().map(|p| p.unit).collect();
        let before = disk.reads().len();

        let (result, events) = run_named(&disk, &image, &strict(), Some("miles"));
        let summary = result.unwrap();
        assert!(summary.complete, "{:?}", summary.counts);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        assert!(matches!(events[0], Event::Started { resumed: true, .. }));
        // The fingerprint is checked, the rest read once, and the unit
        // that failed reread by the recovery pass.
        let again = disk.reads()[before..].to_vec();
        for unit in &again {
            assert!(
                !captured.contains(unit) || prints.contains(unit),
                "captured unit {unit} was read again"
            );
        }
        assert!(again.iter().filter(|&&u| u == 60).count() >= 2);
    }

    #[test]
    fn a_strict_resume_changes_nothing_it_cannot_verify() {
        let named = || Arc::new(MemoryDisk::new(100, 512, None));
        let failing = || {
            let disk = named();
            disk.fault(
                0,
                Fault::Fail {
                    code: 0x8000,
                    times: 1000,
                },
            );
            disk
        };
        let plain = || MemoryDisk::new(100, 512, None);
        let with_volumes = |serials: &[u32], extended: bool| {
            Arc::new(plain().with_volumes(Volumes {
                serials: serials.to_vec(),
                extended,
            }))
        };
        let forgetful = || {
            let disk = plain().with_volumes(Volumes::new(&[5]));
            disk.forget();
            Arc::new(disk)
        };
        let miles = Some("miles");
        // What it is; the disk imaged and by which server; the disk
        // resumed and by which server.
        type Case = (
            &'static str,
            Arc<MemoryDisk>,
            Option<&'static str>,
            Arc<MemoryDisk>,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            ("another machine", named(), miles, named(), Some("julian")),
            ("a server without a name", named(), miles, named(), None),
            ("a map without the machine", named(), None, named(), miles),
            (
                "another disk",
                named(),
                miles,
                Arc::new(plain().with_seed(1000)),
                miles,
            ),
            (
                "an unreadable fingerprint",
                named(),
                miles,
                failing(),
                miles,
            ),
            (
                "other volumes",
                with_volumes(&[5], false),
                miles,
                with_volumes(&[7], false),
                miles,
            ),
            (
                "an extended partition now",
                with_volumes(&[5], false),
                miles,
                with_volumes(&[5], true),
                miles,
            ),
            (
                "no extended partition now",
                with_volumes(&[5], true),
                miles,
                with_volumes(&[5], false),
                miles,
            ),
            (
                "drive and volumes no longer reported",
                with_volumes(&[5], false),
                miles,
                forgetful(),
                miles,
            ),
        ];
        for (what, first, imaged_by, disk, resumed_by) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("disk.img");
            interrupted(&first, &image, imaged_by);
            // A stale manifest and a reread log beside it, and an image
            // shorter than the disk: none may change.
            let paths = Paths::new(&image);
            fs::write(&paths.manifest, b"{\"status\": \"complete\"}").unwrap();
            fs::write(&paths.reads, b"").unwrap();
            let len = fs::metadata(&image).unwrap().len();
            OpenOptions::new()
                .write(true)
                .open(&image)
                .unwrap()
                .set_len(len / 2)
                .unwrap();
            let before = snapshot(&image);
            let (result, _) = run_named(&disk, &image, &strict(), resumed_by);
            assert!(
                matches!(result, Err(Error::Unverified(_))),
                "{what}: {result:?}"
            );
            assert_eq!(snapshot(&image), before, "{what}");
        }
    }

    #[test]
    fn a_strict_resume_checks_again_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None).with_volumes(Volumes::new(&[5])));
        interrupted(&disk, &image, Some("miles"));
        // A unit after the crash takes so long that the link restarts,
        // and the client then no longer reports the disk's drive or
        // volumes.
        disk.fault(90, Fault::Forget(Duration::from_millis(1500)));
        let mut opts = strict();
        opts.session.response_timeout = Some(Duration::from_millis(100));
        opts.session.storage_timeout = Duration::from_millis(100);
        let (mut link, server) = serve_named(disk.clone(), 4090, Some("miles"));
        let mut at_restart = None;
        let result = capture(&mut link, &image, &opts, &mut never, &mut |e| {
            if let Event::LinkLost(_) = e {
                at_restart = Some(snapshot(&image));
            }
        });
        drop(link);
        server.join().unwrap();
        assert!(
            matches!(&result, Err(Error::Unverified(why)) if why.contains("no longer reports")),
            "{result:?}"
        );
        // Nothing written after the restart: no more units, no manifest.
        let at_restart = at_restart.expect("the link was restarted");
        assert_eq!(snapshot(&image), at_restart);
        assert!(!Paths::new(&image).manifest.exists());
    }

    #[test]
    fn a_strict_resume_refuses_what_changed_since_it_was_chosen() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        interrupted(&disk, &image, Some("miles"));
        let chosen = || {
            let found = super::super::resume::find(tmp.path()).unwrap();
            Options {
                expect: Some(found.candidates[0].expected.clone()),
                ..strict()
            }
        };
        let paths = Paths::new(&image);

        // The map replaced by another, valid, one after the choice.
        let opts = chosen();
        let mut map = Map::load(&paths.map).unwrap();
        map.set(0, 1, Entry::MISSING);
        map.save(&paths.map).unwrap();
        let before = snapshot(&image);
        let (result, _) = run_named(&disk, &image, &opts, Some("miles"));
        assert!(
            matches!(&result, Err(Error::Unverified(why)) if why.contains("has changed since")),
            "{result:?}"
        );
        assert_eq!(snapshot(&image), before);

        // The image's length changed after the choice.
        let opts = chosen();
        let len = fs::metadata(&image).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&image)
            .unwrap()
            .set_len(len - 512)
            .unwrap();
        let before = snapshot(&image);
        let (result, _) = run_named(&disk, &image, &opts, Some("miles"));
        assert!(
            matches!(&result, Err(Error::Unverified(why)) if why.contains("not the")),
            "{result:?}"
        );
        assert_eq!(snapshot(&image), before);

        // As chosen: it resumes.
        let (result, _) = run_named(&disk, &image, &chosen(), Some("miles"));
        assert!(result.unwrap().complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    #[cfg(unix)]
    #[test]
    fn a_strict_resume_writes_through_no_link() {
        use std::os::unix::fs::symlink;
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        // Each file replaced by a link after the image was chosen.
        for suffix in ["", ".map", ".json", ".reads", ".map.tmp", ".json.tmp"] {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("disk.img");
            interrupted(&disk, &image, Some("miles"));
            let found = super::super::resume::find(tmp.path()).unwrap();
            let opts = Options {
                expect: Some(found.candidates[0].expected.clone()),
                ..strict()
            };
            let here = tmp.path().join(format!("disk.img{suffix}"));
            let there = tmp.path().join("elsewhere");
            if here.exists() {
                fs::rename(&here, &there).unwrap();
            }
            symlink(&there, &here).unwrap();
            let target = fs::read(&there).ok();
            let (result, _) = run_named(&disk, &image, &opts, Some("miles"));
            assert!(
                matches!(&result, Err(Error::Unverified(why)) if why.contains("symbolic link")),
                "{suffix}: {result:?}"
            );
            assert_eq!(fs::read(&there).ok(), target, "{suffix}");
        }
        // The explicit resume is as before: it follows a link to an image.
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        interrupted(&disk, &image, Some("miles"));
        let there = tmp.path().join("elsewhere.img");
        fs::rename(&image, &there).unwrap();
        symlink(&there, &image).unwrap();
        let (result, _) = run_named(&disk, &image, &options(), Some("miles"));
        assert!(result.unwrap().complete);
        assert_eq!(fs::read(&there).unwrap(), disk.image());
    }

    #[test]
    fn a_strict_resume_needs_a_map() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(10, 512, None));
        let (result, _) = run_named(&disk, &image, &strict(), Some("miles"));
        assert!(matches!(result, Err(Error::NotResumable(_))), "{result:?}");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_damaged_map_leaves_the_image_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(50, 512, None));
        let crashing = Options {
            halt_after: Some(3),
            ..options()
        };
        assert!(run(&disk, &image, &crashing, &mut never).0.is_err());
        let map = Paths::new(&image).map;
        let text = fs::read(&map).unwrap();
        fs::write(&map, &text[..text.len() / 2]).unwrap();

        let held = fs::read(&image).unwrap();
        let reads = disk.reads().len();

        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(
            matches!(result, Err(Error::MapUnusable { .. })),
            "{result:?}"
        );
        assert_eq!(fs::read(&image).unwrap(), held);
        assert_eq!(fs::read(&map).unwrap(), &text[..text.len() / 2]);
        assert_eq!(disk.reads().len(), reads);
    }

    impl Options {
        fn with_mode(self, mode: Mode) -> Self {
            Options {
                mode: Some(mode),
                ..self
            }
        }
    }

    fn recovering(passes: u32) -> Options {
        Options {
            recover: passes,
            ..options()
        }
    }

    #[test]
    fn recovery_rereads_a_failed_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(100, 512, None));
        // One more failure than the first read's attempt and 3 retries.
        disk.fault(
            70,
            Fault::Fail {
                code: 0x10,
                times: 5,
            },
        );
        let (result, events) = run(&disk, &image, &recovering(2), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        assert!(events.contains(&Event::Recovering { pass: 1, units: 1 }));
        assert!(events.contains(&Event::Recovered { unit: 70 }));
        // Nothing left for a second pass.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Recovering { pass: 2, .. }))
        );
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.get(70).state, State::Captured);
        assert_eq!(map.get(70).attempts, 2);
        assert!(!summary.paths.reads.exists());
    }

    #[test]
    fn recovery_leaves_a_dead_unit_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(30, 512, None));
        disk.fault(
            3,
            Fault::Fail {
                code: 0x10,
                times: 1000,
            },
        );
        let opts = Options {
            retries: 0,
            ..recovering(3)
        };
        let (result, _) = run(&disk, &image, &opts, &mut never);
        let summary = result.unwrap();
        assert!(!summary.complete);
        assert_eq!(summary.counts.failed, 1);
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!((map.get(3).attempts, map.get(3).retries), (4, 0));
        assert_eq!(disk.reads().iter().filter(|&&u| u == 3).count(), 4);
    }

    #[test]
    fn a_clean_reread_clears_a_suspect_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(30, 512, None));
        disk.fault(4, Fault::Suspect(0x11));
        disk.fault(5, Fault::Suspect(0x11));
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert_eq!(result.unwrap().counts.suspect, 2);
        // Unit 4 now reads with no status; unit 5 still has one.
        disk.clear(4);
        let (result, events) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        assert!(events.contains(&Event::Recovering { pass: 1, units: 2 }));
        assert_eq!((summary.counts.suspect, summary.counts.conflicting), (1, 0));
        let map = Map::load(&summary.paths.map).unwrap();
        assert!(!map.get(4).suspect());
        assert!(map.get(5).suspect());
        assert_eq!(map.get(5).attempts, 2);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    #[test]
    fn a_failed_reread_is_recorded_beside_the_data() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(30, 512, None));
        disk.fault(8, Fault::Suspect(0x11));
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(result.is_ok());

        // The unit now fails: the image keeps what was read, with its
        // status, and the failure is recorded separately.
        disk.fault(
            8,
            Fault::Fail {
                code: 0x10,
                times: 1000,
            },
        );
        let (result, events) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        assert!(events.contains(&Event::RereadFailed {
            unit: 8,
            code: 0x10
        }));
        assert!(summary.complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        let map = Map::load(&summary.paths.map).unwrap();
        let e = map.get(8);
        assert_eq!(e.state, State::Captured);
        assert_eq!((e.code, e.reread_failures, e.reread_code), (0x11, 1, 0x10));
        assert_eq!(e.attempts, 2);

        // A clean reread clears the data's status, but the failure stays
        // on record and the unit stays suspect.
        disk.clear(8);
        let (result, _) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        let map = Map::load(&summary.paths.map).unwrap();
        let e = map.get(8);
        assert_eq!((e.code, e.reread_failures, e.reread_code), (0, 1, 0x10));
        assert!(e.suspect());
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["suspect"][0]["start"], 8);
        assert_eq!(json["suspect"][0]["reread_failures"], 1);
        assert_eq!(json["suspect"][0]["reread_code"], 0x10);
    }

    #[test]
    fn rereads_that_disagree_are_kept_and_the_majority_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(30, 512, None));
        disk.fault(6, Fault::Suspect(0x11));
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(result.is_ok());
        let first = disk.unit(6);
        let other = disk.unit(1000);

        // A reread that differs: a conflict, and the image keeps the
        // first version.
        disk.fault(6, Fault::Data(1000));
        let (result, events) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        assert!(events.contains(&Event::Conflict { unit: 6 }));
        assert_eq!(summary.counts.conflicting, 1);
        let image_unit = |n: usize| fs::read(&image).unwrap()[n * 512..(n + 1) * 512].to_vec();
        assert_eq!(image_unit(6), first);
        let log = Log::open(&summary.paths.reads).unwrap();
        let versions: Vec<(&[u8], Option<&str>, u32, u16)> = log
            .reads(6)
            .iter()
            .map(|r| (&r.data[..], r.time.as_deref(), r.attempt, r.code))
            .collect();
        assert_eq!(versions.len(), 2);
        assert_eq!(
            (versions[0].0, versions[0].1, versions[0].2, versions[0].3),
            (&first[..], None, 1, 0x11)
        );
        assert_eq!(
            (versions[1].0, versions[1].2, versions[1].3),
            (&other[..], 2, 0)
        );
        assert!(versions[1].1.is_some());

        // Another pass reads the new version again: two of three, so it
        // goes in the image, and the unit stays conflicting.
        let (result, events) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        assert!(!events.iter().any(|e| matches!(e, Event::Conflict { .. })));
        assert_eq!(image_unit(6), other);
        assert_eq!(Log::open(&summary.paths.reads).unwrap().reads(6).len(), 3);
        let map = Map::load(&summary.paths.map).unwrap();
        assert!(map.get(6).conflict);
        assert!(!map.get(6).suspect());
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["conflicting"][0]["start"], 6);
        assert_eq!(json["reads"], "disk.img.reads");
        assert_eq!(json["sha256"], manifest::sha256(&fs::read(&image).unwrap()));
    }

    #[test]
    fn a_recovery_pass_survives_a_lost_link() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(40, 512, None));
        for unit in [10, 20, 30] {
            disk.fault(
                unit,
                Fault::Fail {
                    code: 0x10,
                    times: 4,
                },
            );
        }
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert_eq!(result.unwrap().counts.failed, 3);
        disk.fault(20, Fault::Slow(Duration::from_millis(1500)));
        let mut opts = recovering(1);
        opts.session.response_timeout = Some(Duration::from_millis(100));
        opts.session.storage_timeout = Duration::from_millis(100);
        let (result, events) = run(&disk, &image, &opts, &mut never);
        let summary = result.unwrap();
        assert!(summary.complete, "{events:?}");
        assert!(events.iter().any(|e| matches!(e, Event::LinkLost(_))));
        // One pass, carried on after the restart rather than begun again.
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Recovering { .. }))
                .count(),
            1
        );
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    fn chs(cylinders: u16, heads: u8, sectors: u8) -> Geometry {
        Geometry {
            cylinders,
            heads,
            sectors,
            first_sector: 1,
        }
    }

    #[test]
    fn the_operator_can_give_the_geometry() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(40, 512, Some(chs(4, 2, 5))));
        let opts = Options {
            geometry: Some(chs(2, 2, 5)),
            ..options()
        };
        let (result, _) = run(&disk, &image, &opts, &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(summary.counts.captured, 20);
        assert_eq!(fs::read(&image).unwrap(), disk.image()[..20 * 512]);
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.source.unit_count, 20);
        assert_eq!(map.source.geometry, Some(map_geometry(chs(2, 2, 5))));
        assert_eq!(
            map.source.reported_geometry,
            Some(map_geometry(chs(4, 2, 5)))
        );
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["source"]["geometry"]["cylinders"], 2);
        assert_eq!(json["source"]["reported_geometry"]["cylinders"], 4);
    }

    #[test]
    fn a_resumed_image_keeps_its_geometry() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let disk = Arc::new(MemoryDisk::new(40, 512, Some(chs(4, 2, 5))).chs_only());
        let crashing = Options {
            geometry: Some(chs(3, 2, 5)),
            halt_after: Some(3),
            ..options()
        };
        assert!(run(&disk, &image, &crashing, &mut never).0.is_err());

        // A different geometry is refused; none at all resumes with the
        // one the image was started with.
        let other = Options {
            geometry: Some(chs(4, 2, 5)),
            ..options()
        };
        let (result, _) = run(&disk, &image, &other, &mut never);
        assert!(matches!(result, Err(Error::SourceChanged(_))), "{result:?}");
        let (result, _) = run(&disk, &image, &options(), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(summary.counts.captured, 30);
        assert_eq!(fs::read(&image).unwrap(), disk.image()[..30 * 512]);
    }

    #[test]
    fn a_geometry_must_fit_the_drive() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let attempt = |disk: MemoryDisk, g: Geometry| {
            let disk = Arc::new(disk);
            let opts = Options {
                geometry: Some(g),
                ..options()
            };
            let (result, _) = run(&disk, &image, &opts, &mut never);
            assert!(disk.reads().is_empty());
            assert!(!image.exists());
            match result {
                Err(Error::BadGeometry(why)) => why,
                other => panic!("{other:?}"),
            }
        };
        let probed = || MemoryDisk::new(40, 512, Some(chs(4, 2, 5)));
        // Without the drive's geometry, the device's is the limit.
        assert!(attempt(probed(), chs(5, 2, 5)).contains("the device's 4/2/5"));
        let drive = || probed().with_drive(chs(8, 2, 9));
        assert!(attempt(drive(), chs(8, 3, 5)).contains("the drive's 8/2/9"));
        assert!(attempt(drive(), chs(8, 2, 10)).contains("larger"));
        assert!(attempt(drive(), chs(0, 2, 5)).contains("at least 1"));
        assert!(attempt(MemoryDisk::new(40, 512, None), chs(4, 2, 5)).contains("CHS"));
    }

    #[test]
    fn a_drive_without_a_medium_geometry_takes_one() {
        let mut d = MemoryDisk::new(0, 512, None)
            .with_drive(chs(80, 2, 18))
            .describe();
        d.addressing = 0;
        let imaged = with_geometry(d.clone(), Some(chs(80, 2, 9))).unwrap();
        assert!(imaged.chs() && !imaged.linear());
        assert_eq!(imaged.unit_count, 1440);
        assert!(with_geometry(d, Some(chs(81, 2, 9))).is_err());
    }

    #[test]
    fn chs_reads_stay_within_a_track() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let geometry = Geometry {
            cylinders: 4,
            heads: 2,
            sectors: 5,
            first_sector: 1,
        };
        let disk = Arc::new(MemoryDisk::new(40, 512, Some(geometry)).chs_only());
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(result.unwrap().complete);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    fn allocated() -> Options {
        Options {
            mode: Some(Mode::Allocated),
            ..options()
        }
    }

    /// A 1.44M floppy holding a FAT12 volume with clusters `used`.
    fn floppy(used: &[u32]) -> Arc<MemoryDisk> {
        let l = fat::build::Layout::floppy();
        Arc::new(
            MemoryDisk::new(2880, 512, None)
                .removable()
                .with_contents(fat::build::volume(&l, used, 0)),
        )
    }

    /// What an allocated image of `disk` holds, given its map: the disk,
    /// with zeros where units were skipped.
    fn expected(disk: &MemoryDisk, map: &Map) -> Vec<u8> {
        (0..disk.units)
            .flat_map(|u| match map.get(u).state {
                State::Skipped => vec![0; 512],
                _ => disk.unit(u),
            })
            .collect()
    }

    /// Each unit read at most once, and none of those skipped.
    fn read_once(disk: &MemoryDisk, map: &Map) {
        let reads = sorted(disk.reads());
        let mut once = reads.clone();
        once.dedup();
        assert_eq!(reads, once, "a unit was read twice");
        for u in reads {
            assert_ne!(map.get(u).state, State::Skipped, "unit {u} was read");
        }
    }

    #[test]
    fn an_allocated_floppy_skips_its_free_clusters() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let used = [2, 3, 4, 9, 100, 101];
        let disk = floppy(&used);
        let (result, events) = run(&disk, &image, &allocated(), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        assert_eq!(summary.mode, Mode::Allocated);
        let map = Map::load(&summary.paths.map).unwrap();
        let plan = map.plan.as_ref().unwrap();
        assert_eq!(plan.volumes[0].fat, fat::Fat::Fat12);
        assert!(!plan.checks.is_empty());
        // The free clusters are skipped, but for those the fingerprint read.
        let l = fat::build::Layout::floppy();
        let free = u64::from(l.clusters()) - used.len() as u64;
        let read_free = map
            .fingerprint
            .iter()
            .filter(|p| p.unit >= l.data_start() && !used.contains(&(p.unit - l.data_start() + 2)))
            .count() as u64;
        assert_eq!(summary.counts.skipped, free - read_free);
        assert_eq!(summary.counts.captured, 2880 - summary.counts.skipped);
        assert_eq!(fs::read(&image).unwrap(), expected(&disk, &map));
        read_once(&disk, &map);
        assert!(events.contains(&Event::Planning));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Planned { skipped, .. } if *skipped == summary.counts.skipped
        )));

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&summary.paths.manifest).unwrap()).unwrap();
        assert_eq!(json["mode"], "allocated");
        assert_eq!(json["status"], "complete");
        assert_eq!(json["plan"]["volumes"][0]["fat"], "fat12");
        assert_eq!(json["counts"]["skipped"], summary.counts.skipped);

        // The skipped units are holes, where the filesystem allows.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&image).unwrap();
            assert_eq!(meta.len(), 2880 * 512);
            assert!(meta.blocks() * 512 < meta.len(), "{} blocks", meta.blocks());
        }
    }

    #[test]
    fn an_allocated_hard_disk_skips_the_free_clusters_of_each_partition() {
        use fat::build::{self, Layout};
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let a = Layout::fat16(20_000);
        let b = Layout::fat16(18_000);
        let units = 63 + 20_000 + 18_000 + 17;
        let mut bytes = vec![0x5A; units as usize * 512];
        build::put(
            &mut bytes,
            0,
            &build::table(&[(0x06, 63, 20_000), (0x04, 20_063, 18_000)]),
        );
        build::put(&mut bytes, 63, &build::volume(&a, &[2, 500, 501], 63));
        build::put(&mut bytes, 20_063, &build::volume(&b, &[7], 20_063));
        let disk = Arc::new(MemoryDisk::new(units, 512, None).with_contents(bytes));
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let summary = result.unwrap();
        assert!(summary.complete);
        let map = Map::load(&summary.paths.map).unwrap();
        let found: Vec<_> = map
            .plan
            .as_ref()
            .unwrap()
            .volumes
            .iter()
            .map(|v| (v.location.as_str(), v.free_clusters))
            .collect();
        assert_eq!(
            found,
            [
                ("partition 1", a.clusters() - 3),
                ("partition 2", b.clusters() - 1)
            ]
        );
        assert_eq!(fs::read(&image).unwrap(), expected(&disk, &map));
        read_once(&disk, &map);
        // The gap before the first partition and the units after the last
        // are read.
        for unit in [1, 62, units - 1] {
            assert_eq!(map.get(unit).state, State::Captured, "unit {unit}");
        }
    }

    #[test]
    fn a_disk_allocated_mode_cannot_trust_is_refused_and_can_be_imaged_raw() {
        use fat::build;
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("disk.img");
        let mut bytes = vec![0x5A; 300 * 512];
        build::put(&mut bytes, 0, &build::table(&[(0x83, 63, 200)]));
        let disk = Arc::new(MemoryDisk::new(300, 512, None).with_contents(bytes));
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let Err(e @ Error::NotAllocatable(_)) = result else {
            panic!("{result:?}")
        };
        assert!(e.to_string().contains("partition 1 has type 83h"), "{e}");
        let map = Map::load(&Paths::new(&image).map).unwrap();
        assert_eq!(map.counts().skipped, 0);
        assert!(map.plan.is_none());

        // In raw mode, the same image resumes and is read whole.
        let raw = Options {
            mode: Some(Mode::Raw),
            ..options()
        };
        let (result, _) = run(&disk, &image, &raw, &mut never);
        let summary = result.unwrap();
        assert!(summary.complete && summary.mode == Mode::Raw);
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    #[test]
    fn an_allocated_image_interrupted_while_planning_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2, 3]);
        // The fingerprint (unit 0 among it) is read first, uncounted; then
        // the FATs, seven units at a time, are the first responses.
        for halt in [1, 2, 3] {
            let _ = fs::remove_file(&image);
            for p in Paths::new(&image).all() {
                let _ = fs::remove_file(p);
            }
            disk.reads.lock().unwrap().clear();
            let crashing = Options {
                halt_after: Some(halt),
                ..allocated()
            };
            let (result, _) = run(&disk, &image, &crashing, &mut never);
            assert!(matches!(result, Err(Error::Halted)), "{result:?}");
            let map = Map::load(&Paths::new(&image).map).unwrap();
            assert!(map.plan.is_none() && map.mode == Mode::Allocated);

            // Resumed without naming the mode: it is the map's.
            let (result, _) = run(&disk, &image, &options(), &mut never);
            let summary = result.unwrap();
            assert!(
                summary.complete && summary.counts.skipped > 2800,
                "{summary:?}"
            );
            let map = Map::load(&summary.paths.map).unwrap();
            assert_eq!(fs::read(&image).unwrap(), expected(&disk, &map));
            // Read again: the fingerprint, to check the disk, and the boot
            // sector and FATs (units 0..19) captured in the run that
            // crashed, from the disk, as it may have changed since; no
            // unit outside them.
            let mut again = disk.reads();
            for p in &map.fingerprint {
                let at = again.iter().rposition(|&u| u == p.unit).unwrap();
                again.remove(at);
            }
            let mut seen = HashSet::new();
            let twice: Vec<u32> = again.into_iter().filter(|&u| !seen.insert(u)).collect();
            assert!(!twice.is_empty(), "halted after {halt}");
            assert!(
                twice.iter().all(|&u| u < 19),
                "halted after {halt}: {twice:?}"
            );
        }
    }

    #[test]
    fn a_link_lost_while_planning_is_restarted() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2, 3]);
        // Unit 12 is in the second FAT.
        disk.fault(12, Fault::Slow(Duration::from_millis(1500)));
        let mut opts = allocated();
        opts.session.response_timeout = Some(Duration::from_millis(100));
        opts.session.storage_timeout = Duration::from_millis(100);
        let (result, events) = run(&disk, &image, &opts, &mut never);
        let summary = result.unwrap();
        assert!(summary.complete && summary.counts.skipped > 2800);
        let lost = events.iter().position(|e| matches!(e, Event::LinkLost(_)));
        let planned = events
            .iter()
            .position(|e| matches!(e, Event::Planned { .. }));
        assert!(lost.unwrap() < planned.unwrap(), "{events:?}");
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(fs::read(&image).unwrap(), expected(&disk, &map));
    }

    /// An allocated image of `disk` interrupted after `halt` responses.
    fn allocated_and_halted(disk: &Arc<MemoryDisk>, image: &Path, halt: usize) {
        let crashing = Options {
            halt_after: Some(halt),
            ..allocated()
        };
        let (result, _) = run(disk, image, &crashing, &mut never);
        assert!(matches!(result, Err(Error::Halted)), "{result:?}");
    }

    #[test]
    fn a_planned_image_checks_its_metadata_again_on_resuming() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2, 3]);
        // Planned (four responses for the FATs), then halted.
        allocated_and_halted(&disk, &image, 6);
        let map = Map::load(&Paths::new(&image).map).unwrap();
        let plan = map.plan.clone().unwrap();
        // The boot sector and both FATs, read cleanly.
        let checked: u32 = plan.checks.iter().map(|c| c.end - c.start).sum();
        assert_eq!(checked, 19);

        disk.reads.lock().unwrap().clear();
        let (result, events) = run(&disk, &image, &options(), &mut never);
        assert!(result.unwrap().complete);
        assert!(events.contains(&Event::CheckingPlan { units: 19 }));
        let reads = sorted(disk.reads());
        assert!((0..19).all(|u| reads.contains(&u)), "{reads:?}");
    }

    #[test]
    fn a_planned_image_whose_metadata_changed_is_left_alone() {
        // Unit 5 (unit 4 of FAT 1) is not a fingerprint unit: it changes,
        // or cannot be read, between runs.
        let faults = [
            (
                Fault::Data(1234),
                "units 0..19 (partition tables, boot sectors or FATs) have changed",
            ),
            (
                Fault::Fail {
                    code: 0x10,
                    times: u32::MAX,
                },
                "unit 5, which the allocated image's plan relied on, could not be read cleanly",
            ),
            (
                Fault::Suspect(0x11),
                "unit 5, which the allocated image's plan relied on",
            ),
        ];
        for (fault, why) in faults {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("floppy.img");
            let disk = floppy(&[2, 3]);
            allocated_and_halted(&disk, &image, 6);
            let before = snapshot(&image);
            disk.fault(5, fault);
            let (result, _) = run(&disk, &image, &options(), &mut never);
            let Err(e @ Error::PlanChanged(_)) = result else {
                panic!("{result:?}")
            };
            assert!(e.to_string().contains(why), "{e}");
            assert!(
                e.to_string().contains("image the disk to a new file"),
                "{e}"
            );
            assert_eq!(snapshot(&image), before, "{why}");
        }
    }

    #[test]
    fn metadata_from_an_earlier_run_is_read_again_before_it_is_relied_on() {
        // Planning interrupted with the first FAT captured; or an image
        // made raw, then allocated. Either way the disk's FAT changes in
        // between, and the plan must not be made from the image's copy.
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2, 3]);
        allocated_and_halted(&disk, &image, 2);
        disk.fault(5, Fault::Data(1234));
        let (result, _) = run(&disk, &image, &options(), &mut never);
        let Err(e @ Error::PlanChanged(_)) = result else {
            panic!("{result:?}")
        };
        assert!(e.to_string().contains("unit 5 reads differently"), "{e}");
        let map = Map::load(&Paths::new(&image).map).unwrap();
        assert!(map.plan.is_none() && map.counts().skipped == 0);

        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2, 3]);
        let crashing = Options {
            halt_after: Some(10),
            ..options()
        };
        let (result, _) = run(&disk, &image, &crashing, &mut never);
        assert!(matches!(result, Err(Error::Halted)), "{result:?}");
        disk.fault(5, Fault::Data(1234));
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        assert!(matches!(result, Err(Error::PlanChanged(_))), "{result:?}");
        let map = Map::load(&Paths::new(&image).map).unwrap();
        assert!(map.plan.is_none() && map.counts().skipped == 0);
    }

    #[test]
    fn recovering_fat_units_the_plan_did_not_rely_on_keeps_it() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[]);
        // Unit 4 (unit 3 of FAT 1) fails the four attempts of the first
        // read, so its clusters are kept, then reads in recovery.
        disk.fault(
            4,
            Fault::Fail {
                code: 0x10,
                times: 4,
            },
        );
        let (result, _) = run(
            &disk,
            &image,
            &recovering(1).with_mode(Mode::Allocated),
            &mut never,
        );
        let summary = result.unwrap();
        assert!(
            summary.complete && summary.counts.failed == 0,
            "{summary:?}"
        );
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.get(4).state, State::Captured);
        let checks = map.plan.clone().unwrap().checks;
        assert!(checks.iter().all(|c| !(c.start..c.end).contains(&4)));
        // Its clusters stay read: recovering it skips nothing more.
        assert_eq!(kept_clusters(&map), fingerprinted_and(&map, 1024..=1365));

        // A FAT unit suspect when planned, and conflicting on a later
        // recovery pass: the plan did not rely on it either.
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[]);
        disk.fault(14, Fault::Suspect(0x11));
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        assert!(result.unwrap().complete);
        disk.fault(14, Fault::Flaky);
        let (result, events) = run(&disk, &image, &recovering(1), &mut never);
        let summary = result.unwrap();
        assert!(events.contains(&Event::Conflict { unit: 14 }), "{events:?}");
        assert!(summary.complete && summary.mode == Mode::Allocated);
        let map = Map::load(&summary.paths.map).unwrap();
        assert!(map.get(14).conflict && map.plan.is_some());
        assert_eq!(kept_clusters(&map), fingerprinted_and(&map, 1365..=1706));
        // And it resumes with its plan checked.
        let (result, events) = run(&disk, &image, &options(), &mut never);
        assert!(result.unwrap().complete);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::CheckingPlan { .. }))
        );
    }

    #[test]
    fn a_plan_whose_metadata_is_no_longer_trusted_is_dropped() {
        // As if a reread had made a unit the plan relied on conflicting,
        // or changed the image's copy of it.
        let tamper: [&dyn Fn(&Path); 2] = [
            &|image| {
                let path = Paths::new(image).map;
                let mut map = Map::load(&path).unwrap();
                map.update(5, |e| e.conflict = true);
                map.save(&path).unwrap();
            },
            &|image| {
                let mut bytes = fs::read(image).unwrap();
                bytes[5 * 512] ^= 0xFF;
                fs::write(image, bytes).unwrap();
            },
        ];
        for (i, tamper) in tamper.iter().enumerate() {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("floppy.img");
            let disk = floppy(&[2, 3]);
            allocated_and_halted(&disk, &image, 6);
            tamper(&image);
            let (result, _) = run(&disk, &image, &options(), &mut never);
            let Err(e @ Error::PlanDropped(_)) = result else {
                panic!("{i}: {result:?}")
            };
            assert!(
                e.to_string()
                    .contains("Run again to find the free clusters afresh"),
                "{e}"
            );
            let map = Map::load(&Paths::new(&image).map).unwrap();
            assert!(map.plan.is_none() && map.counts().skipped == 0, "{i}");
            assert!(!map.complete());
            let json: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(Paths::new(&image).manifest).unwrap())
                    .unwrap();
            assert_eq!(json["status"], "incomplete", "{i}");
            assert!(json.get("plan").is_none(), "{i}");

            // Run again, it plans afresh from the disk. With unit 5 now
            // conflicting, its clusters are kept and the rest skipped; with
            // the image's copy of unit 5 unlike the disk's, it refuses.
            let (result, _) = run(&disk, &image, &options(), &mut never);
            if i == 0 {
                let summary = result.unwrap();
                assert!(summary.complete && summary.counts.skipped > 2000);
                let map = Map::load(&summary.paths.map).unwrap();
                assert_eq!(fs::read(&image).unwrap(), expected(&disk, &map));
                assert_eq!(
                    kept_clusters(&map),
                    fingerprinted_and(&map, (2..4).chain(1365..=1706))
                );
            } else {
                assert!(matches!(result, Err(Error::PlanChanged(_))), "{result:?}");
            }
        }
    }

    #[test]
    fn units_are_noted_as_read_only_while_planning() {
        let peak = || UNTRACKED_PEAK.with(|p| p.replace(0));
        let tmp = tempfile::tempdir().unwrap();
        // A raw image notes nothing.
        let disk = Arc::new(MemoryDisk::new(500, 512, None));
        peak();
        let (result, _) = run(&disk, &tmp.path().join("raw.img"), &options(), &mut never);
        assert!(result.unwrap().complete);
        assert_eq!(peak(), 0);
        // An allocated one notes the units read until it is planned, then
        // forgets them: none are held while its data is read.
        let disk = floppy(&[2, 3]);
        let image = tmp.path().join("floppy.img");
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        assert!(result.unwrap().complete);
        assert_eq!(peak(), 0);
        // Nor when it resumes, planned.
        let (result, _) = run(&disk, &image, &options(), &mut never);
        assert!(result.unwrap().complete);
        assert_eq!(peak(), 0);
    }

    #[test]
    fn metadata_that_does_not_reread_cleanly_is_not_checked_later() {
        // Unit 5 (unit 4 of FAT 1) was captured cleanly in an earlier run
        // (planning interrupted, or a raw image), and fails when read
        // again to plan: its clusters are kept, it is left out of the
        // checks, and a later resume does not fail over it.
        type Earlier<'a> = &'a dyn Fn(&Arc<MemoryDisk>, &Path);
        let earlier: [Earlier; 2] = [
            &|disk, image| allocated_and_halted(disk, image, 3),
            &|disk, image| {
                let crashing = Options {
                    halt_after: Some(10),
                    ..options()
                };
                let (result, _) = run(disk, image, &crashing, &mut never);
                assert!(matches!(result, Err(Error::Halted)), "{result:?}");
            },
        ];
        for (i, earlier) in earlier.iter().enumerate() {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("floppy.img");
            let disk = floppy(&[]);
            earlier(&disk, &image);
            let map = Map::load(&Paths::new(&image).map).unwrap();
            assert!(trusted(&map.get(5)), "{i}");
            disk.fault(
                5,
                Fault::Fail {
                    code: 0x10,
                    times: u32::MAX,
                },
            );
            let (result, _) = run(&disk, &image, &allocated(), &mut never);
            let summary = result.unwrap();
            assert!(summary.complete, "{i}: {summary:?}");
            let map = Map::load(&summary.paths.map).unwrap();
            let checks = &map.plan.as_ref().unwrap().checks;
            assert!(
                checks.iter().all(|c| !(c.start..c.end).contains(&5)),
                "{i}: {checks:?}"
            );
            // The rest of the boot sector and FATs are checked.
            let checked: u32 = checks.iter().map(|c| c.end - c.start).sum();
            assert_eq!(checked, 18, "{i}: {checks:?}");
            let expected = fingerprinted_and(&map, 1365..=1706);
            let read_before: Vec<u32> = kept_clusters(&map)
                .into_iter()
                .filter(|n| !expected.contains(n))
                .collect();
            // Besides those, only clusters a raw run read before are kept.
            assert!(i == 1 || read_before.is_empty(), "{i}: {read_before:?}");

            let (result, events) = run(&disk, &image, &options(), &mut never);
            assert!(result.unwrap().complete, "{i}");
            assert!(events.contains(&Event::CheckingPlan { units: 18 }), "{i}");
        }
    }

    #[test]
    fn the_mode_of_a_resumed_image_can_change() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[2]);
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        assert!(result.unwrap().counts.skipped > 0);

        // To raw: the skipped units are read.
        let raw = Options {
            mode: Some(Mode::Raw),
            ..options()
        };
        let (result, _) = run(&disk, &image, &raw, &mut never);
        let summary = result.unwrap();
        assert_eq!((summary.counts.skipped, summary.counts.captured), (0, 2880));
        assert_eq!(fs::read(&image).unwrap(), disk.image());
        let map = Map::load(&summary.paths.map).unwrap();
        assert!(map.plan.is_none() && map.mode == Mode::Raw);

        // To allocated: nothing already read is skipped.
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let summary = result.unwrap();
        assert_eq!((summary.counts.skipped, summary.mode), (0, Mode::Allocated));
        assert_eq!(fs::read(&image).unwrap(), disk.image());
    }

    /// The clusters of a 1.44M floppy that an image's map does not skip.
    fn kept_clusters(map: &Map) -> Vec<u32> {
        let l = fat::build::Layout::floppy();
        (2..l.clusters() + 2)
            .filter(|&n| map.get(l.cluster(n)).state != State::Skipped)
            .collect()
    }

    /// The clusters an empty floppy keeps: those the fingerprint read, and
    /// `more`.
    fn fingerprinted_and(map: &Map, more: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let l = fat::build::Layout::floppy();
        let mut v: Vec<u32> = map
            .fingerprint
            .iter()
            .filter(|p| p.unit >= l.data_start())
            .map(|p| p.unit - l.data_start() + 2)
            .chain(more)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn fat_units_read_with_a_warning_keep_their_clusters() {
        // Unit 3 of FAT 1 (unit 4), and unit 4 of FAT 2 (unit 14): FAT12
        // entry 1365 spans units 3 and 4 of a FAT.
        for (unit, clusters) in [(4, 1024..=1365), (14, 1365..=1706)] {
            let tmp = tempfile::tempdir().unwrap();
            let image = tmp.path().join("floppy.img");
            let disk = floppy(&[]);
            disk.fault(unit, Fault::Suspect(0x11));
            let (result, _) = run(&disk, &image, &allocated(), &mut never);
            let summary = result.unwrap();
            // Suspect, but read: the image is complete, the unit suspect.
            assert!(summary.complete && summary.counts.suspect == 1);
            let map = Map::load(&summary.paths.map).unwrap();
            assert!(map.get(unit).suspect());
            assert_eq!(kept_clusters(&map), fingerprinted_and(&map, clusters));
        }
    }

    #[test]
    fn a_boot_sector_read_with_a_warning_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[]);
        disk.fault(0, Fault::Suspect(0x11));
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let Err(e @ Error::NotAllocatable(_)) = result else {
            panic!("{result:?}")
        };
        assert!(
            e.to_string()
                .contains("the boot sector of disk (unit 0) could not be read cleanly"),
            "{e}"
        );
    }

    #[test]
    fn metadata_captured_before_as_suspect_or_conflicting_is_not_relied_on() {
        // Imaged raw and interrupted, with the FATs captured; then made
        // allocated. Unit 5 (unit 4 of FAT 1) was suspect, unit 14 (unit
        // 4 of FAT 2) conflicting, unit 16 (unit 6 of FAT 2) had a reread
        // fail.
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[]);
        let crashing = Options {
            halt_after: Some(6),
            ..options()
        };
        let (result, _) = run(&disk, &image, &crashing, &mut never);
        assert!(matches!(result, Err(Error::Halted)), "{result:?}");
        let path = Paths::new(&image).map;
        let mut map = Map::load(&path).unwrap();
        for unit in 0..19 {
            assert_eq!(map.get(unit).state, State::Captured, "unit {unit}");
        }
        map.update(5, |e| e.code = 0x11);
        map.update(14, |e| e.conflict = true);
        map.update(16, |e| {
            e.reread_failures = 1;
            e.reread_code = 0x10;
        });
        map.save(&path).unwrap();
        // Clusters the raw run read are kept, whatever the FAT says.
        let l = fat::build::Layout::floppy();
        let read_raw: Vec<u32> = (2..l.clusters() + 2)
            .filter(|&n| map.get(l.cluster(n)).state == State::Captured)
            .collect();
        assert!(!read_raw.is_empty());

        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let map = Map::load(&result.unwrap().paths.map).unwrap();
        // Unit 4 of a FAT holds entries 1366..1706, and 1365 spans units 3
        // and 4; unit 6, 2048..2389, and 2389 spans units 6 and 7.
        let expected = fingerprinted_and(&map, (1365..=1706).chain(2048..=2389).chain(read_raw));
        assert_eq!(kept_clusters(&map), expected);
    }

    #[test]
    fn a_failed_fat_unit_keeps_its_clusters_and_is_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let image = tmp.path().join("floppy.img");
        let disk = floppy(&[]);
        // Unit 4 is unit 3 of the first FAT. The second copy reads, but
        // cannot speak for the first.
        disk.fault(
            4,
            Fault::Fail {
                code: 0x10,
                times: u32::MAX,
            },
        );
        let (result, _) = run(&disk, &image, &allocated(), &mut never);
        let summary = result.unwrap();
        assert!(!summary.complete);
        assert_eq!(summary.counts.failed, 1);
        let map = Map::load(&summary.paths.map).unwrap();
        assert_eq!(map.get(4).state, State::Failed);
        // Copy 2 says the clusters in unit 3 are free, copy 1 cannot say,
        // so they are read; those of other units are skipped.
        let l = fat::build::Layout::floppy();
        assert_eq!(map.get(l.cluster(1100)).state, State::Captured);
        assert_eq!(map.get(l.cluster(1500)).state, State::Skipped);
    }
}
