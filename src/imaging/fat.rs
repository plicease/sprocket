// SPDX-License-Identifier: MIT
//! Allocated-only imaging (`docs/imaging.md`, issue #13): which units of a
//! disk are free clusters of a FAT filesystem, and so need not be read.
//!
//! The planner reads the partition table (and the extended partition's
//! chain), each volume's boot sector, and every copy of each FAT, through a
//! [`Reader`] that captures what it reads. It never follows a cluster
//! chain or a directory: a cluster is allocated when its FAT entry is not
//! zero, so lost chains, bad and reserved clusters are all kept. A cluster
//! is free only when every copy of the FAT says so, each with the whole of
//! its entry read: where any copy's entry could not be read, it is kept.
//!
//! Everything else is kept too: the partition tables, reserved sectors
//! (boot sectors, FSInfo, backups), the FATs, FAT12/16 root directories,
//! the units after the last whole cluster, units of a partition past the
//! end of its volume, and unpartitioned gaps.
//!
//! It fails closed: a partition that is not FAT, a boot sector or table
//! that is missing, unreadable or inconsistent, or anything ambiguous, is
//! refused with the reason, and nothing is skipped.

use serde::{Deserialize, Serialize};

/// The disk as the planner needs to know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk {
    pub units: u32,
    pub unit_size: u16,
    /// Unit 0 holds a partition table (a hard disk), rather than a
    /// volume's boot sector (a floppy).
    pub partitioned: bool,
}

/// Reads units for the planner.
pub trait Reader {
    type Error;
    /// Units `start..start + count`, each `None` if it could not be read
    /// cleanly: it failed, or what was read is not to be relied on (read
    /// with a warning, or differently on different reads).
    fn read(&mut self, start: u32, count: u32) -> Result<Vec<Option<Vec<u8>>>, Self::Error>;
}

/// Why a disk could not be planned.
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// The layout is not one the planner can trust: why.
    Refused(String),
    /// The reader failed.
    Read(E),
}

/// A FAT variant, by its count of clusters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fat {
    Fat12,
    Fat16,
    Fat32,
}

impl Fat {
    fn bits(self) -> u64 {
        match self {
            Fat::Fat12 => 12,
            Fat::Fat16 => 16,
            Fat::Fat32 => 32,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Fat::Fat12 => "FAT12",
            Fat::Fat16 => "FAT16",
            Fat::Fat32 => "FAT32",
        }
    }
}

/// A FAT volume found on the disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    /// Where it is: `disk` for a volume filling an unpartitioned disk, or
    /// `partition N`, numbered 1 to 4 for the primary partitions and from
    /// 5 for the logical ones, in the order of the extended partition's
    /// chain.
    pub location: String,
    /// Its first unit on the disk.
    pub start: u32,
    /// Its units, as its boot sector says.
    pub units: u32,
    pub fat: Fat,
    /// Units per cluster.
    pub cluster_units: u32,
    pub clusters: u32,
    /// Clusters free in every readable copy of the FAT, not read.
    pub free_clusters: u32,
}

impl Volume {
    pub fn describe(&self) -> String {
        format!(
            "{} (units {}..{}): {}, {} of {} clusters of {} units free",
            self.location,
            self.start,
            u64::from(self.start) + u64::from(self.units),
            self.fat.name(),
            self.free_clusters,
            self.clusters,
            self.cluster_units
        )
    }
}

/// What to read of a disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub volumes: Vec<Volume>,
    /// Units `start..end` not to read, in order, without overlaps.
    pub skip: Vec<(u32, u32)>,
}

/// Partition types taken as FAT12 or FAT16 (checked against the boot
/// sector), and as FAT32.
const FAT_SMALL: [u8; 4] = [0x01, 0x04, 0x06, 0x0E];
const FAT_32: [u8; 2] = [0x0B, 0x0C];
/// Extended partitions, holding a chain of logical ones.
const EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];
/// Most logical partitions followed, against a chain that loops.
const MAX_LOGICAL: u32 = 128;

fn refuse<T, E>(why: impl Into<String>) -> Result<T, Error<E>> {
    Err(Error::Refused(why.into()))
}

fn one<R: Reader>(r: &mut R, unit: u32) -> Result<Option<Vec<u8>>, Error<R::Error>> {
    Ok(r.read(unit, 1).map_err(Error::Read)?.pop().flatten())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn signed(sector: &[u8]) -> bool {
    sector[510] == 0x55 && sector[511] == 0xAA
}

/// One entry of a partition table.
#[derive(Clone, Copy, Debug)]
struct Entry {
    status: u8,
    kind: u8,
    start: u32,
    size: u32,
}

impl Entry {
    fn unused(&self) -> bool {
        self.kind == 0
    }

    /// A status byte is 80h (bootable) or 00h; anything else is not a
    /// partition table, or a damaged one.
    fn check_status<E>(&self, what: &str) -> Result<(), Error<E>> {
        if self.status != 0 && self.status != 0x80 {
            return refuse(format!(
                "{what} has status {:02X}h, neither 00h nor 80h; the partition table may be \
                 damaged",
                self.status
            ));
        }
        Ok(())
    }
}

fn entries(sector: &[u8]) -> [Entry; 4] {
    std::array::from_fn(|i| {
        let e = &sector[0x1BE + 16 * i..0x1BE + 16 * (i + 1)];
        Entry {
            status: e[0],
            kind: e[4],
            start: u32_at(e, 8),
            size: u32_at(e, 12),
        }
    })
}

/// A partition to look for a FAT volume in.
struct Found {
    location: String,
    start: u32,
    len: u32,
    kind: Option<u8>,
}

/// Plan an allocated-only image of `disk`, reading through `r`.
pub fn plan<R: Reader>(r: &mut R, disk: Disk) -> Result<Plan, Error<R::Error>> {
    if disk.unit_size < 512 {
        return refuse(format!(
            "its {}-byte units are too small to hold a FAT boot sector",
            disk.unit_size
        ));
    }
    let found = if disk.partitioned {
        partitions(r, disk)?
    } else {
        vec![Found {
            location: "disk".to_string(),
            start: 0,
            len: disk.units,
            kind: None,
        }]
    };
    let mut plan = Plan {
        volumes: Vec::new(),
        skip: Vec::new(),
    };
    for f in found {
        let (volume, skip) = volume(r, disk, &f)?;
        plan.volumes.push(volume);
        plan.skip.extend(skip);
    }
    plan.skip.sort_unstable();
    Ok(plan)
}

/// The FAT partitions in the partition table, primary and logical.
fn partitions<R: Reader>(r: &mut R, disk: Disk) -> Result<Vec<Found>, Error<R::Error>> {
    let Some(mbr) = one(r, 0)? else {
        return refuse("unit 0, the partition table, could not be read cleanly");
    };
    if !signed(&mbr) {
        return refuse("unit 0 holds no partition table (no 55AAh signature)");
    }
    let mut found = Vec::new();
    // Every partition's units, the extended one's included, for overlaps.
    let mut taken: Vec<(u32, u32, String)> = Vec::new();
    let mut extended = None;
    for (i, e) in entries(&mbr).into_iter().enumerate() {
        let location = format!("partition {}", i + 1);
        if e.unused() {
            continue;
        }
        e.check_status(&location)?;
        let end = within(&location, e.start, e.size, 1, disk.units)?;
        taken.push((e.start, end, location.clone()));
        if EXTENDED.contains(&e.kind) {
            if extended.is_some() {
                return refuse("the partition table lists more than one extended partition");
            }
            extended = Some((e.start, end));
        } else if FAT_SMALL.contains(&e.kind) || FAT_32.contains(&e.kind) {
            found.push(Found {
                location,
                start: e.start,
                len: e.size,
                kind: Some(e.kind),
            });
        } else {
            return refuse(format!(
                "{location} has type {:02X}h, which is not a FAT type",
                e.kind
            ));
        }
    }
    overlaps(&mut taken)?;
    if let Some((start, end)) = extended {
        found.extend(logical(r, start, end)?);
    }
    if found.is_empty() {
        return refuse("the partition table lists no FAT partition");
    }
    Ok(found)
}

/// `start + size`, if units `start..start + size` are at least `min` and
/// end by `end`.
fn within<E>(location: &str, start: u32, size: u32, min: u32, end: u32) -> Result<u32, Error<E>> {
    match start.checked_add(size) {
        Some(last) if size > 0 && start >= min && last <= end => Ok(last),
        _ => refuse(format!(
            "{location} (units {start}..{}) does not fit within units {min}..{end}",
            u64::from(start) + u64::from(size)
        )),
    }
}

fn overlaps<E>(taken: &mut [(u32, u32, String)]) -> Result<(), Error<E>> {
    taken.sort();
    for pair in taken.windows(2) {
        if pair[1].0 < pair[0].1 {
            return refuse(format!("{} overlaps {}", pair[0].2, pair[1].2));
        }
    }
    Ok(())
}

/// The logical partitions in the extended partition `start..end`. Each
/// extended boot record's logical partition must lie within its extent:
/// the whole extended partition for the first, and for each one after,
/// the extent the record before declared for it.
fn logical<R: Reader>(r: &mut R, start: u32, end: u32) -> Result<Vec<Found>, Error<R::Error>> {
    let mut found = Vec::new();
    let mut at = start;
    let mut extent_end = end;
    // Each record and its partition lie after the one before, so the chain
    // cannot loop.
    let mut after;
    for number in 5..5 + MAX_LOGICAL {
        let Some(ebr) = one(r, at)? else {
            return refuse(format!(
                "unit {at}, an extended boot record, could not be read cleanly"
            ));
        };
        if !signed(&ebr) {
            return refuse(format!(
                "unit {at} should be an extended boot record, and has no 55AAh signature"
            ));
        }
        let [first, link, rest @ ..] = entries(&ebr);
        if rest.iter().any(|e| !e.unused() || e.size != 0) {
            return refuse(format!(
                "the extended boot record at unit {at} has more than two entries"
            ));
        }
        after = at + 1;
        let location = format!("partition {number}");
        first.check_status(&location)?;
        link.check_status(&format!(
            "the link of the extended boot record at unit {at}"
        ))?;
        if !first.unused() {
            let Some(first_unit) = at.checked_add(first.start) else {
                return refuse(format!("{location} starts beyond the disk"));
            };
            let last = within(&location, first_unit, first.size, after, extent_end)?;
            if !(FAT_SMALL.contains(&first.kind) || FAT_32.contains(&first.kind)) {
                return refuse(format!(
                    "{location} has type {:02X}h, which is not a FAT type",
                    first.kind
                ));
            }
            found.push(Found {
                location,
                start: first_unit,
                len: first.size,
                kind: Some(first.kind),
            });
            after = last;
        }
        if link.unused() {
            return Ok(found);
        }
        if !EXTENDED.contains(&link.kind) {
            return refuse(format!(
                "the extended boot record at unit {at} links to a partition of type {:02X}h",
                link.kind
            ));
        }
        let next = start.checked_add(link.start);
        match next.and_then(|next| Some((next, next.checked_add(link.size)?))) {
            Some((next, next_end)) if next >= after && link.size > 0 && next_end <= end => {
                at = next;
                extent_end = next_end;
            }
            _ => {
                return refuse(format!(
                    "the extended boot record at unit {at} links to units {}..{}, outside \
                     the extended partition (units {start}..{end}), or back before its own \
                     logical partition",
                    u64::from(start) + u64::from(link.start),
                    u64::from(start) + u64::from(link.start) + u64::from(link.size)
                ));
            }
        }
    }
    refuse(format!(
        "the extended partition holds more than {MAX_LOGICAL} logical partitions"
    ))
}

/// A FAT boot sector's parameters (its BIOS parameter block).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bpb {
    bytes_per_sector: u16,
    cluster_units: u32,
    reserved: u32,
    fats: u32,
    fat_units: u32,
    total: u32,
    media: u8,
    /// The first unit of cluster 2, from the volume's start.
    data_start: u32,
    clusters: u32,
    fat: Fat,
    /// FAT32's root directory cluster.
    root_cluster: u32,
}

impl Bpb {
    fn parse(b: &[u8]) -> Result<Self, String> {
        if b[0] != 0xEB && b[0] != 0xE9 {
            return Err(
                "its boot sector does not begin with a jump: no FAT boot sector, or \
                 one from before DOS 2"
                    .to_string(),
            );
        }
        let bytes_per_sector = u16_at(b, 0x0B);
        if !bytes_per_sector.is_power_of_two() || !(512..=4096).contains(&bytes_per_sector) {
            return Err(format!(
                "its boot sector gives {bytes_per_sector} bytes per sector"
            ));
        }
        let cluster_units = u32::from(b[0x0D]);
        if !cluster_units.is_power_of_two() {
            return Err(format!(
                "its boot sector gives {cluster_units} sectors per cluster"
            ));
        }
        let reserved = u32::from(u16_at(b, 0x0E));
        if reserved == 0 {
            return Err("its boot sector gives no reserved sectors".to_string());
        }
        let fats = u32::from(b[0x10]);
        if !(1..=2).contains(&fats) {
            return Err(format!("its boot sector gives {fats} FATs"));
        }
        let root_entries = u32::from(u16_at(b, 0x11));
        let media = b[0x15];
        if media != 0xF0 && media < 0xF8 {
            return Err(format!("its boot sector gives media byte {media:02X}h"));
        }
        let total = match u16_at(b, 0x13) {
            0 => u32_at(b, 0x20),
            n => u32::from(n),
        };
        let fat16_units = u32::from(u16_at(b, 0x16));
        let big = fat16_units == 0;
        let fat_units = if big { u32_at(b, 0x24) } else { fat16_units };
        if total == 0 || fat_units == 0 {
            return Err("its boot sector gives no sectors, or no sectors per FAT".to_string());
        }
        if big && (root_entries != 0 || u16_at(b, 0x2A) != 0) {
            return Err(
                "its boot sector is FAT32's, with root directory entries or a version \
                 other than 0"
                    .to_string(),
            );
        }
        if big {
            // BPB_ExtFlags: bits 0-3 the active FAT, bit 7 set when only that
            // one is kept up to date; the rest reserved. Without mirroring the
            // other copies may be stale, and which one counts rests on a
            // single field: not trusted for now.
            let flags = u16_at(b, 0x28);
            let active = u32::from(flags & 0x0F);
            if flags & !0x008F != 0 {
                return Err(format!(
                    "its boot sector's FAT32 flags ({flags:04X}h) set reserved bits"
                ));
            }
            if active >= fats {
                return Err(format!(
                    "its boot sector's FAT32 flags ({flags:04X}h) make FAT {} active, of {fats}",
                    active + 1
                ));
            }
            if flags & 0x0080 != 0 {
                return Err(format!(
                    "its boot sector's FAT32 flags ({flags:04X}h) turn off mirroring, so only \
                     FAT {} is kept up to date; allocated mode does not yet read one FAT alone",
                    active + 1
                ));
            }
        }
        let bps = u64::from(bytes_per_sector);
        if !big && (root_entries == 0 || u64::from(root_entries) * 32 % bps != 0) {
            return Err(format!(
                "its boot sector gives {root_entries} root directory entries, which do not \
                 fill whole sectors as FAT12 and FAT16 need"
            ));
        }
        let root_units = (u64::from(root_entries) * 32).div_ceil(bps);
        let data_start = u64::from(reserved) + u64::from(fats) * u64::from(fat_units) + root_units;
        if data_start >= u64::from(total) {
            return Err(format!(
                "its boot sector puts the data area at sector {data_start}, not within its \
                 {total} sectors"
            ));
        }
        let clusters = (u64::from(total) - data_start) / u64::from(cluster_units);
        let fat = match clusters {
            0 => return Err("its boot sector leaves room for no clusters".to_string()),
            1..4085 => Fat::Fat12,
            4085..65525 => Fat::Fat16,
            _ => Fat::Fat32,
        };
        if big != (fat == Fat::Fat32) {
            return Err(format!(
                "its boot sector is laid out as {}, and its {clusters} clusters make it {}",
                if big { "FAT32" } else { "FAT12 or FAT16" },
                fat.name()
            ));
        }
        let entries = u64::from(fat_units) * bps * 8 / fat.bits();
        if entries < clusters + 2 {
            return Err(format!(
                "its FAT has room for {entries} entries, not the {} its clusters need",
                clusters + 2
            ));
        }
        let root_cluster = if big { u32_at(b, 0x2C) } else { 0 };
        if big && !(2..clusters + 2).contains(&u64::from(root_cluster)) {
            return Err(format!(
                "its boot sector puts the root directory in cluster {root_cluster}, which \
                 does not exist"
            ));
        }
        Ok(Bpb {
            bytes_per_sector,
            cluster_units,
            reserved,
            fats,
            fat_units,
            total,
            media,
            data_start: data_start as u32,
            clusters: clusters as u32,
            fat,
            root_cluster,
        })
    }
}

/// One copy of a FAT: its bytes, and which of its units could be read.
struct Copy {
    bytes: Vec<u8>,
    readable: Vec<bool>,
    unit_size: usize,
}

impl Copy {
    fn new(units: Vec<Option<Vec<u8>>>, unit_size: usize) -> Self {
        let readable = units.iter().map(Option::is_some).collect();
        let bytes = units
            .into_iter()
            .flat_map(|u| u.unwrap_or_else(|| vec![0; unit_size]))
            .collect();
        Copy {
            bytes,
            readable,
            unit_size,
        }
    }

    /// Cluster `n`'s entry, if every byte of it could be read.
    fn entry(&self, fat: Fat, n: u32) -> Option<u32> {
        let n = n as usize;
        let (at, len) = match fat {
            Fat::Fat12 => (n + n / 2, 2),
            Fat::Fat16 => (n * 2, 2),
            Fat::Fat32 => (n * 4, 4),
        };
        let units = at / self.unit_size..=(at + len - 1) / self.unit_size;
        if !units.into_iter().all(|u| self.readable[u]) {
            return None;
        }
        let b = &self.bytes;
        Some(match fat {
            Fat::Fat12 => {
                let v = u32::from(u16_at(b, at));
                if n % 2 == 1 { v >> 4 } else { v & 0xFFF }
            }
            Fat::Fat16 => u32::from(u16_at(b, at)),
            Fat::Fat32 => u32_at(b, at) & 0x0FFF_FFFF,
        })
    }
}

/// Check a FAT copy's two reserved entries, where they could be read:
/// entry 0 is the media byte with every higher bit set, and entry 1 marks
/// an end of chain. FAT16 and FAT32 keep two flags in entry 1, for a
/// volume not cleanly unmounted and one with a disk error (bits 15 and 14,
/// or 27 and 26), which may be clear.
fn reserved_entries(copy: &Copy, bpb: &Bpb) -> Result<(), String> {
    let (high, flags, ones) = match bpb.fat {
        Fat::Fat12 => (0xF00, 0, 0xFFF),
        Fat::Fat16 => (0xFF00, 0xC000, 0xFFFF),
        Fat::Fat32 => (0x0FFF_FF00, 0x0C00_0000, 0x0FFF_FFFF),
    };
    let media = high | u32::from(bpb.media);
    if let Some(v) = copy.entry(bpb.fat, 0)
        && v != media
    {
        return Err(format!(
            "begins with entry {v:X}h, not {media:X}h for the media byte {:02X}h its boot \
             sector gives",
            bpb.media
        ));
    }
    if let Some(v) = copy.entry(bpb.fat, 1)
        && (v | flags) < ones - 7
    {
        return Err(format!("has entry 1 {v:X}h, which does not end a chain"));
    }
    Ok(())
}

/// The FAT volume in `f`, and the units of its free clusters.
#[allow(clippy::type_complexity)]
fn volume<R: Reader>(
    r: &mut R,
    disk: Disk,
    f: &Found,
) -> Result<(Volume, Vec<(u32, u32)>), Error<R::Error>> {
    let location = &f.location;
    let Some(boot) = one(r, f.start)? else {
        return refuse(format!(
            "the boot sector of {location} (unit {}) could not be read cleanly",
            f.start
        ));
    };
    let bpb = Bpb::parse(&boot).or_else(|why| refuse(format!("{location}: {why}")))?;
    // A floppy's boot sector may lack the signature: the BIOS does not
    // check it there, and early DOS floppies are not known always to have
    // it. A partition's, or a FAT32 one's, must have it.
    if !signed(&boot) && (f.kind.is_some() || bpb.fat == Fat::Fat32) {
        return refuse(format!(
            "{location}: its boot sector (unit {}) has no 55AAh signature",
            f.start
        ));
    }
    if bpb.bytes_per_sector != disk.unit_size {
        return refuse(format!(
            "{location}: its boot sector gives {} bytes per sector, and the disk's units are \
             {} bytes",
            bpb.bytes_per_sector, disk.unit_size
        ));
    }
    if bpb.total > f.len {
        return refuse(format!(
            "{location}: its boot sector gives {} sectors, more than the {} it has",
            bpb.total, f.len
        ));
    }
    let agrees = match f.kind {
        None => true,
        Some(0x01) => bpb.fat == Fat::Fat12,
        Some(kind) if FAT_32.contains(&kind) => bpb.fat == Fat::Fat32,
        Some(_) => bpb.fat == Fat::Fat16,
    };
    if !agrees {
        return refuse(format!(
            "{location} has type {:02X}h, and its boot sector describes {}",
            f.kind.unwrap_or(0),
            bpb.fat.name()
        ));
    }
    let unit_size = usize::from(disk.unit_size);
    let mut copies = Vec::new();
    for i in 0..bpb.fats {
        let first = f.start + bpb.reserved + i * bpb.fat_units;
        let copy = Copy::new(
            r.read(first, bpb.fat_units).map_err(Error::Read)?,
            unit_size,
        );
        reserved_entries(&copy, &bpb)
            .or_else(|why| refuse(format!("{location}: copy {} of its FAT {why}", i + 1)))?;
        copies.push(copy);
    }
    // Free only if every copy's whole entry was read, and is zero: a copy
    // that could not be read might be the one that allocates it.
    let free = |n: u32| copies.iter().all(|c| c.entry(bpb.fat, n) == Some(0));
    if bpb.fat == Fat::Fat32
        && copies
            .iter()
            .any(|c| c.entry(bpb.fat, bpb.root_cluster) == Some(0))
    {
        return refuse(format!(
            "{location}: its root directory's cluster {} is free in its FAT",
            bpb.root_cluster
        ));
    }
    let data = f.start + bpb.data_start;
    let mut skip: Vec<(u32, u32)> = Vec::new();
    let mut free_clusters = 0;
    for n in 2..bpb.clusters + 2 {
        if !free(n) {
            continue;
        }
        free_clusters += 1;
        let start = data + (n - 2) * bpb.cluster_units;
        let end = start + bpb.cluster_units;
        match skip.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => skip.push((start, end)),
        }
    }
    Ok((
        Volume {
            location: location.clone(),
            start: f.start,
            units: bpb.total,
            fat: bpb.fat,
            cluster_units: bpb.cluster_units,
            clusters: bpb.clusters,
            free_clusters,
        },
        skip,
    ))
}

/// Builders of FAT disks, for tests.
#[cfg(test)]
pub(crate) mod build {
    use super::Fat;

    /// A FAT volume's layout.
    #[derive(Clone, Copy, Debug)]
    pub struct Layout {
        pub fat: Fat,
        pub total: u32,
        pub cluster_units: u8,
        pub reserved: u16,
        pub fats: u8,
        pub root_entries: u16,
        pub fat_units: u32,
        pub media: u8,
        /// FAT32's `BPB_ExtFlags`.
        pub ext_flags: u16,
    }

    impl Layout {
        /// A 1.44M floppy's.
        pub fn floppy() -> Self {
            Layout {
                fat: Fat::Fat12,
                total: 2880,
                cluster_units: 1,
                reserved: 1,
                fats: 2,
                root_entries: 224,
                fat_units: 9,
                media: 0xF0,
                ext_flags: 0,
            }
        }

        /// A small FAT16 volume.
        pub fn fat16(total: u32) -> Self {
            Layout {
                fat: Fat::Fat16,
                total,
                cluster_units: 4,
                reserved: 1,
                fats: 2,
                root_entries: 512,
                fat_units: (total / 4 * 2).div_ceil(512) + 1,
                media: 0xF8,
                ext_flags: 0,
            }
        }

        /// A small FAT32 volume (smaller than FAT32 is meant to be, but
        /// with clusters enough to be FAT32).
        pub fn fat32(total: u32) -> Self {
            Layout {
                fat: Fat::Fat32,
                total,
                cluster_units: 1,
                reserved: 32,
                fats: 2,
                root_entries: 0,
                fat_units: (total * 4).div_ceil(512) + 1,
                media: 0xF8,
                ext_flags: 0,
            }
        }

        pub fn data_start(&self) -> u32 {
            u32::from(self.reserved)
                + u32::from(self.fats) * self.fat_units
                + (u32::from(self.root_entries) * 32).div_ceil(512)
        }

        /// The first unit of cluster `n`, from the volume's start.
        pub fn cluster(&self, n: u32) -> u32 {
            self.data_start() + (n - 2) * u32::from(self.cluster_units)
        }

        pub fn clusters(&self) -> u32 {
            (self.total - self.data_start()) / u32::from(self.cluster_units)
        }
    }

    /// A volume laid out as `l`, with `used` clusters allocated (each
    /// holding its number), at `hidden` units from the disk's start.
    pub fn volume(l: &Layout, used: &[u32], hidden: u32) -> Vec<u8> {
        let mut v = vec![0u8; l.total as usize * 512];
        // Free units hold a pattern, so that skipping them shows.
        for (i, b) in v.iter_mut().enumerate() {
            *b = 0xE5 ^ (i / 512) as u8;
        }
        let boot = &mut v[..512];
        boot.fill(0);
        boot[0] = 0xEB;
        boot[1] = 0x3C;
        boot[2] = 0x90;
        boot[3..11].copy_from_slice(b"SPROCKET");
        boot[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        boot[0x0D] = l.cluster_units;
        boot[0x0E..0x10].copy_from_slice(&l.reserved.to_le_bytes());
        boot[0x10] = l.fats;
        boot[0x11..0x13].copy_from_slice(&l.root_entries.to_le_bytes());
        if l.total < 0x10000 && l.fat != Fat::Fat32 {
            boot[0x13..0x15].copy_from_slice(&(l.total as u16).to_le_bytes());
        } else {
            boot[0x20..0x24].copy_from_slice(&l.total.to_le_bytes());
        }
        boot[0x15] = l.media;
        boot[0x1C..0x20].copy_from_slice(&hidden.to_le_bytes());
        if l.fat == Fat::Fat32 {
            boot[0x24..0x28].copy_from_slice(&l.fat_units.to_le_bytes());
            boot[0x28..0x2A].copy_from_slice(&l.ext_flags.to_le_bytes());
            boot[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        } else {
            boot[0x16..0x18].copy_from_slice(&(l.fat_units as u16).to_le_bytes());
        }
        boot[510] = 0x55;
        boot[511] = 0xAA;
        for unit in 1..u32::from(l.reserved) {
            v[unit as usize * 512..][..512].fill(0);
        }
        let mut table = vec![0u8; l.fat_units as usize * 512];
        let eoc = match l.fat {
            Fat::Fat12 => 0xFFF,
            Fat::Fat16 => 0xFFFF,
            Fat::Fat32 => 0x0FFF_FFFF,
        };
        set(&mut table, l.fat, 0, 0xFFFF_FF00 | u32::from(l.media));
        set(&mut table, l.fat, 1, eoc);
        for &n in used {
            set(&mut table, l.fat, n, eoc);
        }
        if l.fat == Fat::Fat32 {
            set(&mut table, l.fat, 2, eoc);
        }
        for copy in 0..u32::from(l.fats) {
            let at = (u32::from(l.reserved) + copy * l.fat_units) as usize * 512;
            v[at..at + table.len()].copy_from_slice(&table);
        }
        let root = (u32::from(l.reserved) + u32::from(l.fats) * l.fat_units) as usize * 512;
        v[root..l.data_start() as usize * 512].fill(0);
        for &n in used {
            let at = l.cluster(n) as usize * 512;
            let len = usize::from(l.cluster_units) * 512;
            for (i, b) in v[at..at + len].iter_mut().enumerate() {
                *b = (n as u8) ^ (i as u8);
            }
        }
        v
    }

    /// Set cluster `n`'s entry in a FAT's bytes.
    pub fn set(table: &mut [u8], fat: Fat, n: u32, value: u32) {
        let n = n as usize;
        match fat {
            Fat::Fat12 => {
                let at = n + n / 2;
                let old = u16::from_le_bytes([table[at], table[at + 1]]);
                let value = (value & 0xFFF) as u16;
                let new = if n % 2 == 1 {
                    (old & 0x000F) | (value << 4)
                } else {
                    (old & 0xF000) | value
                };
                table[at..at + 2].copy_from_slice(&new.to_le_bytes());
            }
            Fat::Fat16 => table[n * 2..n * 2 + 2].copy_from_slice(&(value as u16).to_le_bytes()),
            Fat::Fat32 => {
                table[n * 4..n * 4 + 4].copy_from_slice(&(value & 0x0FFF_FFFF).to_le_bytes())
            }
        }
    }

    /// A partition table: `(type, start, size)` for each entry used.
    pub fn table(parts: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut s = vec![0u8; 512];
        for (i, &(kind, start, size)) in parts.iter().enumerate() {
            let e = &mut s[0x1BE + 16 * i..0x1BE + 16 * (i + 1)];
            e[0] = if i == 0 { 0x80 } else { 0 };
            e[4] = kind;
            e[8..12].copy_from_slice(&start.to_le_bytes());
            e[12..16].copy_from_slice(&size.to_le_bytes());
        }
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    /// Put `bytes` at unit `unit` of `disk`.
    pub fn put(disk: &mut [u8], unit: u32, bytes: &[u8]) {
        disk[unit as usize * 512..][..bytes.len()].copy_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::build::{self, Layout};
    use super::*;

    /// A disk in memory, some of whose units do not read.
    struct Memory {
        bytes: Vec<u8>,
        bad: HashSet<u32>,
        reads: Vec<u32>,
    }

    impl Memory {
        fn new(bytes: Vec<u8>) -> Self {
            Memory {
                bytes,
                bad: HashSet::new(),
                reads: Vec::new(),
            }
        }

        fn disk(&self, partitioned: bool) -> Disk {
            Disk {
                units: (self.bytes.len() / 512) as u32,
                unit_size: 512,
                partitioned,
            }
        }
    }

    impl Reader for Memory {
        type Error = ();
        fn read(&mut self, start: u32, count: u32) -> Result<Vec<Option<Vec<u8>>>, ()> {
            Ok((start..start + count)
                .map(|u| {
                    self.reads.push(u);
                    let at = u as usize * 512;
                    (!self.bad.contains(&u))
                        .then(|| self.bytes.get(at..at + 512).map(<[u8]>::to_vec))
                        .flatten()
                })
                .collect())
        }
    }

    fn run(m: &mut Memory, partitioned: bool) -> Result<Plan, Error<()>> {
        let disk = m.disk(partitioned);
        plan(m, disk)
    }

    fn refused(result: Result<Plan, Error<()>>) -> String {
        match result {
            Err(Error::Refused(why)) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// Units of `layout` (at `at`) that are free clusters, as ranges.
    fn free_units(l: &Layout, at: u32, used: &[u32]) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        for n in 2..l.clusters() + 2 {
            if used.contains(&n) || (l.fat == Fat::Fat32 && n == 2) {
                continue;
            }
            let start = at + l.cluster(n);
            let end = start + u32::from(l.cluster_units);
            match out.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => out.push((start, end)),
            }
        }
        out
    }

    #[test]
    fn a_floppy_skips_its_free_clusters() {
        let l = Layout::floppy();
        // Fragmented: a file in 2..5 and 9, another in 7 and 100..103.
        let used = [2, 3, 4, 9, 7, 100, 101, 102];
        let mut m = Memory::new(build::volume(&l, &used, 0));
        let plan = run(&mut m, false).unwrap();
        assert_eq!(plan.skip, free_units(&l, 0, &used));
        assert_eq!(plan.skip[0], (l.cluster(5), l.cluster(7)));
        let v = &plan.volumes[0];
        assert_eq!((v.fat, v.start, v.units), (Fat::Fat12, 0, 2880));
        assert_eq!((v.clusters, v.free_clusters), (2847, 2847 - 8));
        // Only the boot sector and the FATs were read.
        let mut reads = m.reads.clone();
        reads.sort_unstable();
        reads.dedup();
        assert_eq!(reads, (0..19).collect::<Vec<_>>());
    }

    #[test]
    fn fat12_entries_at_odd_and_even_clusters_and_across_units() {
        let l = Layout::floppy();
        // Entry 341 spans units 0 and 1 of the FAT (bytes 511 and 512).
        let used = [340, 341, 342, 682, 683];
        let mut m = Memory::new(build::volume(&l, &used, 0));
        let plan = run(&mut m, false).unwrap();
        assert_eq!(plan.skip, free_units(&l, 0, &used));
    }

    #[test]
    fn fat16_and_fat32_in_primary_and_logical_partitions() {
        let a = Layout::fat16(40_000);
        let b = Layout::fat32(140_000);
        let c = Layout::fat16(20_000);
        let (a_at, ext_at) = (63, 40_063);
        let (b_at, c_ebr) = (ext_at + 63, ext_at + 63 + 140_000);
        let c_at = c_ebr + 63;
        let units = c_at + 20_000 + 5;
        let mut disk = vec![0u8; units as usize * 512];
        build::put(
            &mut disk,
            0,
            &build::table(&[(0x06, a_at, 40_000), (0x0F, ext_at, units - ext_at)]),
        );
        let mut ebr = build::table(&[(0x0C, 63, 140_000), (0x05, c_ebr - ext_at, 20_063)]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, ext_at, &ebr);
        let mut ebr = build::table(&[(0x06, 63, 20_000)]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, c_ebr, &ebr);
        build::put(&mut disk, a_at, &build::volume(&a, &[2, 3, 50], a_at));
        build::put(&mut disk, b_at, &build::volume(&b, &[3, 70_000], b_at));
        build::put(&mut disk, c_at, &build::volume(&c, &[], c_at));
        let mut m = Memory::new(disk);
        let plan = run(&mut m, true).unwrap();
        let mut expected = free_units(&a, a_at, &[2, 3, 50]);
        expected.extend(free_units(&b, b_at, &[3, 70_000]));
        expected.extend(free_units(&c, c_at, &[]));
        assert_eq!(plan.skip, expected);
        let found: Vec<_> = plan
            .volumes
            .iter()
            .map(|v| (v.location.as_str(), v.start, v.fat))
            .collect();
        assert_eq!(
            found,
            [
                ("partition 1", a_at, Fat::Fat16),
                ("partition 5", b_at, Fat::Fat32),
                ("partition 6", c_at, Fat::Fat16)
            ]
        );
        // The tables, gaps and the units after the last whole cluster are
        // never skipped.
        for (start, end) in &plan.skip {
            for keep in [0, 1, 62, ext_at, c_ebr, units - 1] {
                assert!(!(start..end).contains(&&keep), "{keep} in {start}..{end}");
            }
        }
    }

    /// The clusters of a plan of `l` that are not skipped.
    fn kept(l: &Layout, plan: &Plan) -> Vec<u32> {
        (2..l.clusters() + 2)
            .filter(|&n| {
                let u = l.cluster(n);
                !plan.skip.iter().any(|&(s, e)| (s..e).contains(&u))
            })
            .collect()
    }

    #[test]
    fn an_unreadable_fat_unit_keeps_its_clusters_though_the_other_copy_reads() {
        let l = Layout::floppy();
        // Unit 3 of FAT 1 is unit 4; of FAT 2, unit 13. Unit 3 is bytes
        // 1536..2048: entry 1024 (at byte 1536) is the first in it, and
        // 1365 (bytes 2047 and 2048) spans it and unit 4 of the FAT.
        let in_unit_3: Vec<u32> = (1024..=1365).collect();
        for bad in [vec![4], vec![13], vec![4, 13]] {
            let mut m = Memory::new(build::volume(&l, &[], 0));
            m.bad.extend(&bad);
            let plan = run(&mut m, false).unwrap();
            assert_eq!(kept(&l, &plan), in_unit_3, "units {bad:?} unreadable");
            let v = &plan.volumes[0];
            assert_eq!(v.free_clusters, l.clusters() - in_unit_3.len() as u32);
        }
        // Unit 4 of FAT 2 (unit 14): 1365 spans units 3 and 4, so it is
        // kept with the entries wholly in unit 4.
        let mut m = Memory::new(build::volume(&l, &[], 0));
        m.bad.insert(14);
        let plan = run(&mut m, false).unwrap();
        assert_eq!(kept(&l, &plan), (1365..=1706).collect::<Vec<_>>());
    }

    #[test]
    fn copies_that_disagree_keep_what_either_allocates() {
        let l = Layout::floppy();
        let mut bytes = build::volume(&l, &[10], 0);
        // FAT 2 also allocates cluster 20; FAT 1 does not.
        let fat2 = (1 + l.fat_units) as usize * 512;
        build::set(&mut bytes[fat2..], Fat::Fat12, 20, 0xFFF);
        let mut m = Memory::new(bytes);
        let plan = run(&mut m, false).unwrap();
        assert_eq!(plan.skip, free_units(&l, 0, &[10, 20]));
    }

    #[test]
    fn bad_reserved_and_lost_clusters_are_kept() {
        let l = Layout::floppy();
        let mut bytes = build::volume(&l, &[], 0);
        for fat in [1usize, 1 + l.fat_units as usize] {
            let t = &mut bytes[fat * 512..];
            build::set(t, Fat::Fat12, 30, 0xFF7); // bad
            build::set(t, Fat::Fat12, 31, 0x001); // reserved
            build::set(t, Fat::Fat12, 32, 33); // a chain no file names
            build::set(t, Fat::Fat12, 33, 0xFFF);
            build::set(t, Fat::Fat12, 34, 0xFF0); // reserved
        }
        let mut m = Memory::new(bytes);
        let plan = run(&mut m, false).unwrap();
        assert_eq!(plan.skip, free_units(&l, 0, &[30, 31, 32, 33, 34]));
    }

    fn partitioned(parts: &[(u8, u32, u32)], units: u32) -> Memory {
        let mut disk = vec![0u8; units as usize * 512];
        build::put(&mut disk, 0, &build::table(parts));
        for &(kind, start, size) in parts {
            // A FAT12 volume in a small partition, else a FAT16 one.
            let l = if size < 10_000 {
                Layout {
                    fat: Fat::Fat12,
                    cluster_units: 1,
                    fat_units: 6,
                    ..Layout::fat16(size)
                }
            } else {
                Layout::fat16(20_000)
            };
            if kind != 0x83 && start + l.total <= units {
                build::put(&mut disk, start, &build::volume(&l, &[], start));
            }
        }
        Memory::new(disk)
    }

    #[test]
    fn layouts_it_cannot_trust_are_refused() {
        let cases: Vec<(Memory, &str)> = vec![
            (
                partitioned(&[(0x06, 63, 20_000), (0x83, 20_063, 1000)], 21_100),
                "partition 2 has type 83h, which is not a FAT type",
            ),
            (
                partitioned(&[(0x06, 63, 20_000), (0x06, 19_000, 20_000)], 40_000),
                "partition 1 overlaps partition 2",
            ),
            (
                partitioned(&[(0x06, 63, 20_000)], 20_000),
                "partition 1 (units 63..20063) does not fit within units 1..20000",
            ),
            (
                partitioned(&[(0x0C, 63, 20_000)], 20_100),
                "partition 1 has type 0Ch, and its boot sector describes FAT16",
            ),
            (
                partitioned(&[(0x01, 63, 20_000)], 20_100),
                "partition 1 has type 01h, and its boot sector describes FAT16",
            ),
            (
                partitioned(&[(0x06, 63, 19_000)], 20_100),
                "partition 1: its boot sector gives 20000 sectors, more than the 19000 it has",
            ),
            (
                partitioned(&[], 100),
                "the partition table lists no FAT partition",
            ),
            (
                partitioned(&[(0x06, 63, 2_000)], 2_100),
                "partition 1 has type 06h, and its boot sector describes FAT12",
            ),
        ];
        for (mut m, why) in cases {
            assert_eq!(refused(run(&mut m, true)), why);
        }

        let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
        m.bytes[511] = 0;
        assert!(refused(run(&mut m, true)).contains("no partition table"));

        let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
        m.bad.insert(63);
        assert!(refused(run(&mut m, true)).contains("(unit 63) could not be read"));

        let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
        m.bad.insert(0);
        assert!(refused(run(&mut m, true)).contains("partition table, could not be read"));
    }

    #[test]
    fn boot_sectors_it_cannot_trust_are_refused() {
        let l = Layout::floppy();
        let check = |change: &dyn Fn(&mut Vec<u8>), why: &str| {
            let mut bytes = build::volume(&l, &[], 0);
            change(&mut bytes);
            let mut m = Memory::new(bytes);
            let got = refused(run(&mut m, false));
            assert!(got.contains(why), "{got:?} lacks {why:?}");
        };
        check(&|b| b[0] = 0, "does not begin with a jump");
        check(&|b| b[0x0B] = 1, "bytes per sector");
        check(&|b| b[0x0D] = 3, "3 sectors per cluster");
        check(&|b| b[0x10] = 0, "0 FATs");
        check(&|b| b[0x15] = 0x12, "media byte 12h");
        check(&|b| b[0x16] = 1, "room for 341 entries");
        check(
            &|b| b[0x13..0x15].copy_from_slice(&3000u16.to_le_bytes()),
            "more than the 2880",
        );
        check(
            &|b| b[512] = 0xF9,
            "copy 1 of its FAT begins with entry FF9h",
        );
        check(
            &|b| b[(1 + 9) * 512] = 0xF9,
            "copy 2 of its FAT begins with entry FF9h",
        );
        // Entry 0's higher bits, and entry 1.
        // FAT12 packs entries 0 and 1 into bytes F0 FF FF: the low nibble
        // of byte 1 is entry 0's high one, its high nibble entry 1's low.
        check(&|b| b[513] = 0xF0, "begins with entry F0h, not FF0h");
        check(
            &|b| b[514] = 0x0F,
            "entry 1 FFh, which does not end a chain",
        );
        check(&|b| b[0x11] = 0, "0 root directory entries");
        check(&|b| b[0x11] = 100, "100 root directory entries");
    }

    #[test]
    fn a_floppy_needs_no_boot_signature_and_a_partition_does() {
        let l = Layout::floppy();
        let mut bytes = build::volume(&l, &[], 0);
        bytes[510] = 0;
        let mut m = Memory::new(bytes);
        assert!(run(&mut m, false).is_ok());

        let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
        m.bytes[63 * 512 + 510] = 0;
        assert!(refused(run(&mut m, true)).contains("(unit 63) has no 55AAh signature"));
    }

    #[test]
    fn fat16_flags_in_entry_1_are_allowed() {
        let fat_units = Layout::fat16(20_000).fat_units as usize;
        for entry1 in [0xFFFF, 0x7FFF, 0xBFFF, 0x3FFF, 0xFFF8] {
            let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
            for fat in [64usize, 64 + fat_units] {
                build::set(&mut m.bytes[fat * 512..], Fat::Fat16, 1, entry1);
            }
            assert!(run(&mut m, true).is_ok(), "entry 1 {entry1:X}h");
        }
        let mut m = partitioned(&[(0x06, 63, 20_000)], 20_100);
        build::set(&mut m.bytes[64 * 512..], Fat::Fat16, 1, 0xFFF0);
        assert!(refused(run(&mut m, true)).contains("entry 1 FFF0h"));
    }

    #[test]
    fn a_free_fat32_root_is_refused() {
        let l = Layout::fat32(140_000);
        let mut bytes = build::volume(&l, &[], 0);
        for fat in [32usize, 32 + l.fat_units as usize] {
            build::set(&mut bytes[fat * 512..], Fat::Fat32, 2, 0);
        }
        let mut m = Memory::new(bytes);
        assert!(refused(run(&mut m, false)).contains("root directory's cluster 2 is free"));
    }

    #[test]
    fn fat32_without_mirroring_or_with_bad_flags_is_refused() {
        let check = |flags: u16, change: &dyn Fn(&mut Memory, &Layout), why: &str| {
            let l = Layout {
                ext_flags: flags,
                ..Layout::fat32(140_000)
            };
            let mut m = Memory::new(build::volume(&l, &[3], 0));
            change(&mut m, &l);
            let got = refused(run(&mut m, false));
            assert!(
                got.contains(why),
                "flags {flags:04X}h: {got:?} lacks {why:?}"
            );
        };
        let nothing = |_: &mut Memory, _: &Layout| {};
        // Mirroring off, FAT 2 active, and the copies differ: FAT 1, which
        // would be stale, allocates nothing past the root.
        let diverged = |m: &mut Memory, l: &Layout| {
            let fat1 = (u32::from(l.reserved) * 512) as usize;
            build::set(&mut m.bytes[fat1..], Fat::Fat32, 3, 0);
        };
        check(0x0081, &diverged, "turn off mirroring, so only FAT 2");
        // Mirroring off, and the active FAT unreadable.
        let unreadable = |m: &mut Memory, l: &Layout| {
            m.bad.insert(u32::from(l.reserved));
        };
        check(0x0080, &unreadable, "turn off mirroring, so only FAT 1");
        // An active FAT that does not exist, with mirroring off or on.
        check(0x0083, &nothing, "make FAT 4 active, of 2");
        check(0x0002, &nothing, "make FAT 3 active, of 2");
        // Reserved bits.
        check(0x0100, &nothing, "set reserved bits");
        check(0x0040, &nothing, "set reserved bits");
        // Mirrored, the active-FAT bits are ignored, as the specification
        // says, and every copy is read.
        let l = Layout {
            ext_flags: 0x0001,
            ..Layout::fat32(140_000)
        };
        let mut m = Memory::new(build::volume(&l, &[3], 0));
        let plan = run(&mut m, false).unwrap();
        assert_eq!(plan.volumes[0].free_clusters, l.clusters() - 2);
    }

    /// A disk with an extended partition at 100 of 40,000 units, holding
    /// a FAT16 volume at 163 and an extended boot record at 20,200 linked
    /// with `link` (type, start, size) and holding `second` at 20,263.
    fn chained(link: (u8, u32, u32), second: (u8, u32, u32)) -> Memory {
        let units = 50_000;
        let mut disk = vec![0u8; units * 512];
        build::put(&mut disk, 0, &build::table(&[(0x05, 100, 40_000)]));
        let mut ebr = build::table(&[(0x06, 63, 20_000), link]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, 100, &ebr);
        let mut ebr = build::table(&[second]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, 20_200, &ebr);
        let l = Layout::fat16(20_000);
        build::put(&mut disk, 163, &build::volume(&l, &[], 163));
        let l = Layout::fat16(19_000);
        build::put(&mut disk, 20_263, &build::volume(&l, &[], 20_263));
        Memory::new(disk)
    }

    #[test]
    fn extended_boot_records_are_checked() {
        let good = |m: &mut Memory| run(m, true).map(|p| p.volumes.len());
        assert_eq!(
            good(&mut chained((0x05, 20_100, 19_063), (0x06, 63, 19_000))),
            Ok(2)
        );
        let cases: Vec<(Memory, &str)> = vec![
            // The second logical partition runs past its record's extent.
            (
                chained((0x05, 20_100, 1_000), (0x06, 63, 19_000)),
                "partition 6 (units 20263..39263) does not fit within units 20201..21200",
            ),
            // The extent runs past the extended partition.
            (
                chained((0x05, 20_100, 30_000), (0x06, 63, 19_000)),
                "links to units 20200..50200, outside the extended partition",
            ),
            (
                chained((0x05, 20_100, 0), (0x06, 63, 19_000)),
                "links to units 20200..20200",
            ),
        ];
        for (mut m, why) in cases {
            let got = refused(run(&mut m, true));
            assert!(got.contains(why), "{got:?} lacks {why:?}");
        }
        // Status bytes, of a logical partition and of a link.
        let mut m = chained((0x05, 20_100, 19_063), (0x06, 63, 19_000));
        m.bytes[20_200 * 512 + 0x1BE] = 0x12;
        assert!(refused(run(&mut m, true)).contains("partition 6 has status 12h"));
        let mut m = chained((0x05, 20_100, 19_063), (0x06, 63, 19_000));
        m.bytes[100 * 512 + 0x1CE] = 0x01;
        assert!(
            refused(run(&mut m, true))
                .contains("the link of the extended boot record at unit 100 has status 01h")
        );
    }

    #[test]
    fn a_looping_chain_of_logical_partitions_is_refused() {
        let units = 50_000;
        let mut disk = vec![0u8; units * 512];
        build::put(&mut disk, 0, &build::table(&[(0x05, 100, 40_000)]));
        // The second record links back to the first.
        let mut ebr = build::table(&[(0x06, 63, 20_000), (0x05, 20_100, 1000)]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, 100, &ebr);
        let mut ebr = build::table(&[(0x00, 0, 0), (0x05, 0, 1000)]);
        ebr[0x1BE] = 0;
        build::put(&mut disk, 20_200, &ebr);
        let l = Layout::fat16(20_000);
        build::put(&mut disk, 163, &build::volume(&l, &[], 163));
        let mut m = Memory::new(disk);
        assert!(refused(run(&mut m, true)).contains("back before its own"));
    }

    #[test]
    fn read_errors_are_passed_on() {
        struct Broken;
        impl Reader for Broken {
            type Error = &'static str;
            fn read(&mut self, _: u32, _: u32) -> Result<Vec<Option<Vec<u8>>>, &'static str> {
                Err("link lost")
            }
        }
        let disk = Disk {
            units: 2880,
            unit_size: 512,
            partitioned: false,
        };
        assert_eq!(plan(&mut Broken, disk), Err(Error::Read("link lost")));
    }
}
