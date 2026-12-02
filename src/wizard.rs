// SPDX-License-Identifier: MIT
//! `sprocket image --ask`: image a new disk by answering questions. The
//! port, baud rate and disk are chosen with the arrow keys; the image is
//! named from the machine's name (advertised by the server, or typed), the
//! disk's format or capacity, its volume serial number when it has one
//! usable serial, and a description ([`sprocket::imaging::naming`]).
//!
//! `sprocket image --resume`: resume an unfinished image in the current
//! directory ([`sprocket::imaging::resume`]), chosen with the arrow keys,
//! only on the machine and disk it was imaged from (a strict capture,
//! [`capture::Options::strict`]).
//!
//! The pieces are kept apart: [`connection`] chooses the port and baud
//! rate for both; [`plan`] the disk, its geometry and the name for
//! `--ask`; [`pick`] the image and recovery passes for `--resume`.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::Context;

use sprocket::imaging::capture;
use sprocket::imaging::map::Origin;
use sprocket::imaging::naming::{self, Parts, Serial};
use sprocket::imaging::resume::{self, Candidate, Found};
use sprocket::native::storage::{self, Descriptor, Geometry};
use sprocket::ports;
use sprocket::prompt::Prompter;
use sprocket::terminal::Terminal;

use crate::{ImageArgs, Listed};

/// Run the wizard, then the capture.
pub fn run(mut args: ImageArgs) -> anyhow::Result<()> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        anyhow::bail!(
            "--ask asks questions, so it needs a terminal on standard input and standard \
             error; give --device and --output instead"
        );
    }
    // The terminal is in raw mode only while questions are asked, so
    // Ctrl-C still stops the program while it waits for the server.
    if !with_prompter(|p| connection(p, &mut args))? {
        anyhow::bail!("cancelled; nothing was written");
    }

    let trace = crate::open_trace(args.trace.as_ref(), "image --ask")?;
    let mut link = crate::open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;
    let options = crate::image_session(&args);
    eprintln!(
        "calling the server on {}; waiting up to {}s (Ctrl-C to stop)",
        args.port, args.wait
    );
    let listed = crate::list_disks(link.as_mut(), &options)?;
    if listed.devices.is_empty() {
        anyhow::bail!("the server offers no disks");
    }
    let settings = Settings::of(&args);
    let Some(plan) = with_prompter(|p| plan(p, &settings, &listed, Path::new("")))? else {
        anyhow::bail!("cancelled; nothing was written");
    };

    let capture_options = capture::Options {
        device: plan.device,
        geometry: plan.geometry,
        naming: Some(plan.parts.naming()),
        new_only: true,
        session: sprocket::native::session::Options {
            previous_session: Some(listed.session),
            ..options
        },
        ..crate::capture_settings(&args)
    };
    crate::run_capture(
        link.as_mut(),
        &plan.path,
        &capture_options,
        false,
        trace.as_ref(),
    )
}

/// Run `--resume`: choose an image here to resume, then resume it, only
/// if the server and disk are verified as the ones imaged before.
pub fn resume(mut args: ImageArgs) -> anyhow::Result<()> {
    // Nothing to resume is found without connecting or asking anything.
    let found = resume::find(Path::new(".")).context("cannot look for images to resume")?;
    for warning in &found.warnings {
        eprintln!("warning: {warning}");
    }
    if found.candidates.is_empty() {
        anyhow::bail!("{}", nothing_to_resume(&found));
    }
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        anyhow::bail!(
            "--resume asks which image to resume, so it needs a terminal on standard input and \
             standard error; give --device and --output to resume one without asking"
        );
    }
    let Some(pick) = with_prompter(|p| pick(p, &found.candidates, &mut args))? else {
        anyhow::bail!("cancelled; nothing was changed");
    };
    let chosen = &found.candidates[pick.index];
    let source = &chosen.map.source;

    let trace = crate::open_trace(args.trace.as_ref(), "image --resume")?;
    let mut link = crate::open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;
    let options = crate::image_session(&args);
    eprintln!(
        "calling the server on {}; waiting up to {}s (Ctrl-C to stop)",
        args.port, args.wait
    );
    let listed = crate::list_disks(link.as_mut(), &options)?;
    // The machine is checked before anything else is asked; the disk is
    // checked again, with its fingerprint, before anything is written.
    capture::verify_host(&source.host, listed.client.name.as_deref())?;
    if !listed.devices.iter().any(|d| d.device == source.device) {
        anyhow::bail!(
            "the server has no device {}, which {} was imaged from; nothing was changed",
            source.device,
            chosen.paths.image.display()
        );
    }
    let question = resume_question(chosen, pick.recover, args.baud);
    if with_prompter(|p| p.yes(&question))? != Some(true) {
        anyhow::bail!("not resumed; nothing was changed");
    }

    let capture_options = resume_options(
        &args,
        chosen,
        pick,
        sprocket::native::session::Options {
            previous_session: Some(listed.session),
            ..options
        },
    );
    crate::run_capture(
        link.as_mut(),
        &chosen.paths.image,
        &capture_options,
        false,
        trace.as_ref(),
    )
}

/// The capture that resumes `chosen` as picked: strictly, as chosen, on
/// its own device, with the chosen retries and recovery passes.
fn resume_options(
    args: &ImageArgs,
    chosen: &Candidate,
    pick: Pick,
    session: sprocket::native::session::Options,
) -> capture::Options {
    capture::Options {
        device: chosen.map.source.device,
        retries: pick.retries,
        recover: pick.recover,
        strict: true,
        expect: Some(chosen.expected.clone()),
        session,
        ..crate::capture_settings(args)
    }
}

/// Why `--resume` has nothing to offer.
fn nothing_to_resume(found: &Found) -> String {
    let mut text = "no image in the current directory can be resumed: --resume looks here (not \
                    below) for progress maps, NAME.img.map, showing units missing, failed, \
                    suspect or conflicting"
        .to_string();
    match found.complete {
        0 => {}
        1 => text.push_str("; 1 image is complete"),
        n => text.push_str(&format!("; {n} images are complete")),
    }
    if !found.warnings.is_empty() {
        text.push_str("; see the warnings above for those that are not offered");
    }
    text
}

/// What [`pick`] chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    /// Which candidate.
    pub index: usize,
    /// Retries per unit on the server.
    pub retries: u8,
    /// Recovery passes.
    pub recover: u32,
}

/// Recovery passes offered.
const PASSES: [u32; 6] = [0, 1, 2, 3, 5, 10];
/// Retries per unit offered.
const RETRIES: [u8; 6] = [0, 1, 2, 3, 5, 10];

/// Choose a number from `offered` and `start` (added if it is not among
/// them), starting at `start`. `None` if cancelled.
fn choose_number<T: Copy + Ord + ToString>(
    p: &mut Prompter,
    question: &str,
    offered: &[T],
    start: T,
) -> io::Result<Option<T>> {
    let mut numbers = offered.to_vec();
    if !numbers.contains(&start) {
        numbers.push(start);
        numbers.sort_unstable();
    }
    let at = numbers.iter().position(|&n| n == start).unwrap_or(0);
    let labels: Vec<String> = numbers.iter().map(ToString::to_string).collect();
    Ok(p.choose(question, &labels, at)?.map(|i| numbers[i]))
}

/// Choose the image to resume (always asked, even of one), then the port,
/// baud rate, retries per unit and recovery passes. Its name, device and geometry are its
/// own, and not asked. `None` if cancelled.
pub fn pick(
    p: &mut Prompter,
    candidates: &[Candidate],
    args: &mut ImageArgs,
) -> io::Result<Option<Pick>> {
    let labels: Vec<String> = candidates.iter().map(Candidate::describe).collect();
    let Some(index) = p.choose("Image to resume:", &labels, 0)? else {
        return Ok(None);
    };
    let c = &candidates[index];
    let source = &c.map.source;
    p.say(&format!(
        "Imaged from: {} (as the server advertised it), device {}, {}{}",
        source.host.name().unwrap_or("?"),
        source.device,
        source.label,
        source.geometry.map_or(String::new(), |g| format!(
            ", by geometry {}/{}/{}",
            g.cylinders, g.heads, g.sectors
        ))
    ))?;
    p.say(&format!(
        "To do: {} units to read, {} to reread",
        c.counts.missing, c.recoverable
    ))?;
    if !connection(p, args)? {
        return Ok(None);
    }
    let retries = if args.given.retries {
        p.say(&format!("Retries per unit: {}", args.retries))?;
        args.retries
    } else {
        match choose_number(
            p,
            "Retries per unit, on the server:",
            &RETRIES,
            args.retries,
        )? {
            Some(n) => n,
            None => return Ok(None),
        }
    };
    // Units to reread need a recovery pass to be reread at all.
    let start = if c.recoverable > 0 {
        args.recover.max(1)
    } else {
        args.recover
    };
    let recover = if args.given.recover {
        p.say(&format!("Recovery passes: {}", args.recover))?;
        args.recover
    } else {
        match choose_number(
            p,
            "Recovery passes over failed, suspect and conflicting units:",
            &PASSES,
            start,
        )? {
            Some(n) => n,
            None => return Ok(None),
        }
    };
    Ok(Some(Pick {
        index,
        retries,
        recover,
    }))
}

/// The question that starts resuming `c`.
fn resume_question(c: &Candidate, recover: u32, baud: u32) -> String {
    let unit = u64::from(c.map.source.unit_size);
    let wire = c.counts.missing * unit * 10 / u64::from(baud.max(1));
    let reread = match (c.recoverable, recover) {
        (0, _) => String::new(),
        (_, 0) => format!(", leaving {} to reread", c.recoverable),
        (n, passes) => format!(", and reread up to {n} in {passes} recovery passes"),
    };
    format!(
        "Resume {} from device {} ({}): read {} units (at least {} on the wire at {baud} \
         baud){reread}?",
        c.paths.image.display(),
        c.map.source.device,
        c.map.source.label,
        c.counts.missing,
        crate::duration(wire),
    )
}

/// Ask questions on the terminal in raw mode, restoring it afterwards
/// whatever happens.
fn with_prompter<T>(f: impl FnOnce(&mut Prompter) -> io::Result<T>) -> anyhow::Result<T> {
    let mut terminal = Terminal::new().context("cannot set up the terminal")?;
    let mut err = io::stderr();
    let width = sprocket::terminal::width().unwrap_or(sprocket::prompt::DEFAULT_WIDTH);
    let result = f(&mut Prompter::new(&mut terminal, &mut err).with_width(width));
    drop(terminal);
    Ok(result?)
}

/// Choose the port and baud rate, starting from the options' values;
/// one given on the command line is used without asking. False if
/// cancelled.
pub fn connection(p: &mut Prompter, args: &mut ImageArgs) -> io::Result<bool> {
    let (choices, at) = ports::ports(ports::system_ports(), &args.port);
    if args.given.port {
        p.say(&format!("Serial port: {}", choices[at]))?;
    } else {
        let labels: Vec<String> = choices.iter().map(ToString::to_string).collect();
        match p.choose("Serial port:", &labels, at)? {
            Some(i) => args.port = choices[i].name.clone(),
            None => return Ok(false),
        }
    }
    if args.port.starts_with("tcp://") {
        return Ok(true);
    }
    let (rates, at) = ports::bauds(args.baud);
    if args.given.baud {
        p.say(&format!("Baud rate: {}", args.baud))?;
    } else {
        let labels: Vec<String> = rates.iter().map(ToString::to_string).collect();
        match p.choose("Baud rate:", &labels, at)? {
            Some(i) => args.baud = rates[i],
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// What [`plan`] needs from the options.
#[derive(Clone, Debug)]
pub struct Settings {
    /// A device to start the choice at, or to use without asking when
    /// `device_given`.
    pub device: Option<u8>,
    pub device_given: bool,
    /// The operator's geometry (`--geometry` or `--format`).
    pub geometry: Option<Geometry>,
    pub mode: Option<crate::ImageMode>,
    pub baud: u32,
}

impl Settings {
    fn of(args: &ImageArgs) -> Self {
        Self {
            device: args.device,
            device_given: args.given.device,
            geometry: args.geometry.or(args.format),
            mode: args.mode,
            baud: args.baud,
        }
    }
}

/// A new image, as the operator chose it.
#[derive(Clone, Debug)]
pub struct Plan {
    pub device: u8,
    pub geometry: Option<Geometry>,
    pub parts: Parts,
    pub path: PathBuf,
}

/// Choose the disk, confirm its geometry, and name its image in `dir`;
/// `None` if the operator cancelled or declined.
pub fn plan(
    p: &mut Prompter,
    settings: &Settings,
    listed: &Listed,
    dir: &Path,
) -> io::Result<Option<Plan>> {
    let Some(d) = choose_disk(p, settings, &listed.devices)? else {
        return Ok(None);
    };
    let Some(geometry) = choose_geometry(p, settings, d)? else {
        return Ok(None);
    };
    let units = geometry.map_or(u64::from(d.unit_count), |g| u64::from(g.units()));
    let format = naming::format(
        d.kind == storage::DiskKind::Removable,
        geometry.or(d.geometry.filter(|_| d.chs())),
        units * u64::from(d.unit_size),
    );

    let Some((machine, machine_from)) = machine(p, listed.client.name.as_deref())? else {
        return Ok(None);
    };
    let Some((serial, serial_from)) = serial(p, d)? else {
        return Ok(None);
    };
    loop {
        let question = if serial.is_some() {
            "Description (optional; Enter for none):"
        } else {
            "Description (required, as the name has no serial number):"
        };
        let Some(description) = p.text(question)? else {
            return Ok(None);
        };
        let parts = Parts {
            machine: machine.clone(),
            machine_from,
            format: format.clone(),
            serial,
            serial_from,
            description,
        };
        if let Err(why) = parts.check() {
            p.say(&format!("Not usable: {why}."))?;
            continue;
        }
        let path = dir.join(parts.file_name());
        let paths = capture::Paths::new(&path);
        if let Some(found) = paths.existing().into_iter().next() {
            // Only an image with its map can be resumed; anything else is
            // left over, and capture would refuse it as orphaned.
            let advice = if paths.map.exists() {
                format!(
                    "to resume it, run sprocket image --device {} --output {}",
                    d.device,
                    path.display()
                )
            } else {
                format!(
                    "{} is left over; move it aside to use this name",
                    found.display()
                )
            };
            p.say(&format!(
                "{} already exists, and is not a new image; {advice}. Give another description.",
                path.display(),
            ))?;
            continue;
        }
        let start = crate::start_question(d, geometry, settings.mode, settings.baud, &path);
        return Ok(match p.yes(&upper_first(&start))? {
            Some(true) => Some(Plan {
                device: d.device,
                geometry,
                parts,
                path,
            }),
            _ => None,
        });
    }
}

fn choose_disk<'d>(
    p: &mut Prompter,
    settings: &Settings,
    devices: &'d [Descriptor],
) -> io::Result<Option<&'d Descriptor>> {
    let position = |n: Option<u8>| n.and_then(|n| devices.iter().position(|d| d.device == n));
    if settings.device_given {
        let Some(i) = position(settings.device) else {
            p.say(&format!(
                "The server has no device {}.",
                settings.device.unwrap_or_default()
            ))?;
            return Ok(None);
        };
        p.say(&format!("Disk: {}", crate::describe_disk(&devices[i])))?;
        return Ok(Some(&devices[i]));
    }
    let labels: Vec<String> = devices.iter().map(disk_choice).collect();
    let at = position(settings.device).unwrap_or(0);
    Ok(p.choose("Disk:", &labels, at)?.map(|i| &devices[i]))
}

/// The operator's geometry, if any: given in the options, or for a disk
/// whose geometry was probed, confirmed or replaced here. The outer
/// `None` if cancelled.
fn choose_geometry(
    p: &mut Prompter,
    settings: &Settings,
    d: &Descriptor,
) -> io::Result<Option<Option<Geometry>>> {
    if settings.geometry.is_some() || !crate::probed(d) {
        return Ok(Some(settings.geometry));
    }
    let g = d.geometry.expect("probed geometry");
    let limit = d.drive_geometry().unwrap_or(g);
    loop {
        let Some(answer) = p.text(&format!(
            "Geometry {}/{}/{} was probed from the inserted disk. Enter to use it, or \
             360, 720, 1.2m, 1.44m or C/H/S:",
            g.cylinders, g.heads, g.sectors
        ))?
        else {
            return Ok(None);
        };
        if answer.is_empty() {
            return Ok(Some(None));
        }
        match crate::parse_format(&answer).or_else(|_| crate::parse_geometry(&answer)) {
            Ok(chosen)
                if chosen.cylinders <= limit.cylinders
                    && chosen.heads <= limit.heads
                    && chosen.sectors <= limit.sectors
                    && chosen.units() > 0 =>
            {
                return Ok(Some(Some(chosen)));
            }
            Ok(_) => p.say(&format!(
                "That does not fit the drive's geometry, {}/{}/{}.",
                limit.cylinders, limit.heads, limit.sectors
            ))?,
            Err(_) => p.say(&format!("Not understood: {answer:?}"))?,
        }
    }
}

/// The machine's name: the server's own, or typed. `None` if cancelled.
fn machine(p: &mut Prompter, advertised: Option<&str>) -> io::Result<Option<(String, Origin)>> {
    if let Some(name) = advertised.filter(|n| !naming::sanitize(n).is_empty()) {
        p.say(&format!("Machine: {name} (advertised by the server)"))?;
        return Ok(Some((name.to_string(), Origin::Advertised)));
    }
    loop {
        let Some(name) = p.text(
            "Machine name (the server advertised none; SPROCKET_NAME on the server sets one):",
        )?
        else {
            return Ok(None);
        };
        if !naming::sanitize(&name).is_empty() {
            return Ok(Some((name, Origin::Operator)));
        }
        p.say("The name needs a letter or digit.")?;
    }
}

/// The volume serial number for the name: the disk's single serial, none
/// if it has no usable one, or typed if the server did not say. `None` if
/// cancelled.
#[allow(clippy::type_complexity)]
fn serial(p: &mut Prompter, d: &Descriptor) -> io::Result<Option<(Option<u32>, Option<Origin>)>> {
    match Serial::of(d.volumes().as_ref()) {
        Serial::One(serial) => {
            p.say(&format!(
                "Volume serial number: {} (reported by the server)",
                storage::format_serial(serial)
            ))?;
            Ok(Some((Some(serial), Some(Origin::Advertised))))
        }
        Serial::Unusable(why) => {
            p.say(&format!("Volume serial number: none in the name, as {why}"))?;
            Ok(Some((None, None)))
        }
        Serial::Unknown => loop {
            let Some(answer) = p.text(
                "Volume serial number, as DIR shows it (such as 1A2B-3C4D); Enter if it has none:",
            )?
            else {
                return Ok(None);
            };
            if answer.is_empty() {
                return Ok(Some((None, None)));
            }
            match naming::parse_serial(&answer) {
                Some(serial) => return Ok(Some((Some(serial), Some(Origin::Operator)))),
                None => p.say(&format!("Not a volume serial number: {answer:?}"))?,
            }
        },
    }
}

/// `text` with its first letter in upper case.
fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or(String::new(), |c| {
        c.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

/// A disk, briefly enough to fit on one line with the choice's arrows:
/// its device, label, size and volumes.
fn disk_choice(d: &Descriptor) -> String {
    let volumes = d
        .volumes()
        .map_or(String::new(), |v| format!(", {}", v.summary()));
    format!(
        "{}: {}, {}{volumes}",
        d.device,
        d.label,
        crate::size(d.capacity())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sprocket::native::session::{Capabilities, ClientInfo, Platform};
    use sprocket::native::storage::{
        CHS, DiskKind, LINEAR, META_DRIVE_GEOMETRY, Volumes, volumes_meta,
    };
    use sprocket::transport::{Transport, memory_pair};

    fn floppy(volumes: Option<&[u32]>) -> Descriptor {
        let mut meta = vec![(META_DRIVE_GEOMETRY, vec![80, 0, 2, 18])];
        meta.extend(volumes.map(|v| volumes_meta(&Volumes::new(v))));
        Descriptor {
            device: 0,
            kind: DiskKind::Removable,
            addressing: CHS,
            unit_size: 512,
            unit_count: 2880,
            geometry: Some(Geometry {
                cylinders: 80,
                heads: 2,
                sectors: 18,
                first_sector: 1,
            }),
            meta,
            label: "BIOS 00 (A:) 1.44M".to_string(),
        }
    }

    fn fixed(volumes: Option<&[u32]>) -> Descriptor {
        Descriptor {
            device: 1,
            kind: DiskKind::Fixed,
            addressing: LINEAR,
            unit_size: 512,
            unit_count: 163_430,
            geometry: None,
            meta: volumes
                .map(|v| volumes_meta(&Volumes::new(v)))
                .into_iter()
                .collect(),
            label: "BIOS 80 fixed 79.8M".to_string(),
        }
    }

    fn listed(name: Option<&str>, devices: Vec<Descriptor>) -> Listed {
        Listed {
            devices,
            client: ClientInfo {
                major: 1,
                minor: 1,
                max_payload: 1024,
                capabilities: Capabilities(0),
                platform: Platform::Dos,
                version: "0.7.0".to_string(),
                name: name.map(str::to_string),
            },
            session: 1,
        }
    }

    fn settings() -> Settings {
        Settings {
            device: None,
            device_given: false,
            geometry: None,
            mode: None,
            baud: 38400,
        }
    }

    const RIGHT: &str = "\x1b[C";

    /// Plan with these keys typed; the plan and what was shown.
    fn typed(
        keys: &str,
        settings: &Settings,
        listed: &Listed,
        dir: &Path,
    ) -> (Option<Plan>, String) {
        let (mut user, mut terminal) = memory_pair();
        user.write_all(keys.as_bytes()).unwrap();
        drop(user);
        let mut out = Vec::new();
        let plan = plan(
            &mut Prompter::new(&mut terminal, &mut out),
            settings,
            listed,
            dir,
        )
        .unwrap();
        (plan, String::from_utf8(out).unwrap())
    }

    fn file(plan: &Option<Plan>) -> String {
        let plan = plan.as_ref().expect("a plan");
        plan.path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn an_advertised_name_and_serial_need_only_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(Some(&[0x1A2B_3C4D]))]);
        // Disk, probed geometry, optional description, then yes.
        let (plan, out) = typed("\r\r\ry\r", &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-1440k-1A2B-3C4D.img");
        let plan = plan.unwrap();
        assert_eq!((plan.device, plan.geometry), (0, None));
        assert_eq!(plan.parts.machine_from, Origin::Advertised);
        assert_eq!(plan.parts.serial_from, Some(Origin::Advertised));
        assert!(out.contains("Machine: miles (advertised by the server)"));
        assert!(out.contains("Volume serial number: 1A2B-3C4D (reported by the server)"));
        // The proposed path is shown before anything starts.
        assert!(out.contains(&format!(
            "into {}",
            tmp.path().join("miles-disc-1440k-1A2B-3C4D.img").display()
        )));
    }

    #[test]
    fn several_partitions_need_a_description() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(
            Some("julian"),
            vec![floppy(None), fixed(Some(&[0x1111_2222, 0x3333_4444]))],
        );
        // Right to the hard disk; an empty description is refused.
        let keys = format!("{RIGHT}\r\rDOS & Games\ry\r");
        let (plan, out) = typed(&keys, &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "julian-disc-80mb-dos-games.img");
        assert!(out.contains("none in the name, as it has more than one partition"));
        assert!(
            out.contains("Not usable: a disk without a usable serial number needs a description.")
        );
        let parts = plan.unwrap().parts;
        assert_eq!((parts.serial, parts.serial_from), (None, None));
    }

    #[test]
    fn an_extended_partition_needs_a_description() {
        let tmp = tempfile::tempdir().unwrap();
        // A lone extended partition, and one beside a primary FAT volume.
        for serials in [&[][..], &[0x1A2B_3C4D][..]] {
            let mut d = fixed(None);
            d.meta.push(volumes_meta(&Volumes {
                serials: serials.to_vec(),
                extended: true,
            }));
            let l = listed(Some("julian"), vec![d]);
            let (plan, out) = typed("\r\rdos\ry\r", &settings(), &l, tmp.path());
            assert_eq!(file(&plan), "julian-disc-80mb-dos.img");
            assert!(out.contains("none in the name, as it has an extended partition"));
            assert!(out.contains("Description (required"));
            let parts = plan.unwrap().parts;
            assert_eq!((parts.serial, parts.serial_from), (None, None));
        }
    }

    #[test]
    fn a_disk_without_a_serial_needs_a_description() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(Some(&[0]))]);
        let (plan, out) = typed("\r\rboot disk\ry\r", &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-1440k-boot-disk.img");
        assert!(out.contains("as its volume has no serial number"));
        assert!(out.contains("Description (required"));
    }

    #[test]
    fn missing_name_and_serial_are_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        // An older server: no name, no volumes.
        let l = listed(None, vec![fixed(None)]);
        let keys = "\r?\rMiles PC\rnot-hex\r1a2b3c4d\r\ry\r";
        let (plan, out) = typed(keys, &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-pc-disc-80mb-1A2B-3C4D.img");
        assert!(out.contains("The name needs a letter or digit."));
        assert!(out.contains("Not a volume serial number: \"not-hex\""));
        let parts = plan.unwrap().parts;
        assert_eq!(parts.machine_from, Origin::Operator);
        assert_eq!(parts.serial_from, Some(Origin::Operator));
        let naming = parts.naming();
        assert_eq!(naming.machine, "Miles PC");

        // No serial typed: a description is required.
        let keys = "\rmiles\r\r\rspare\ry\r";
        let (plan, _) = typed(keys, &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-80mb-spare.img");
    }

    #[test]
    fn existing_images_are_not_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(Some(&[0x1A2B_3C4D]))]);
        let left = |name: &str| std::fs::write(tmp.path().join(name), b"").unwrap();
        left("miles-disc-1440k-1A2B-3C4D.img");
        // Only a map, from a capture whose image was moved away; only a
        // reread log; only a manifest.
        left("miles-disc-1440k-1A2B-3C4D-disk-2.img.map");
        left("miles-disc-1440k-1A2B-3C4D-disk-3.img.reads");
        left("miles-disc-1440k-1A2B-3C4D-disk-4.img.json");
        let keys = "\r\r\rdisk 2\rdisk 3\rdisk 4\rdisk 5\ry\r";
        let (plan, out) = typed(keys, &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-1440k-1A2B-3C4D-disk-5.img");
        assert_eq!(
            out.matches("already exists, and is not a new image")
                .count(),
            4
        );
        // Only the one with a map can be resumed.
        assert_eq!(out.matches("sprocket image --device 0 --output").count(), 1);
        assert!(out.contains("disk-3.img.reads is left over; move it aside"));
        assert!(out.contains("disk-4.img.json is left over; move it aside"));
    }

    #[test]
    fn the_geometry_can_be_replaced_and_names_the_format() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(Some(&[7]))]);
        // Too large for the drive, then not understood, then 720K.
        let (plan, out) = typed("\r80/2/36\rbig\r720\r\ry\r", &settings(), &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-720k-0000-0007.img");
        assert_eq!(plan.unwrap().geometry.unwrap().units(), 1440);
        assert!(out.contains("does not fit the drive's geometry, 80/2/18"));
        assert!(out.contains("Not understood: \"big\""));

        // A geometry from the options is used without asking.
        let given = Settings {
            geometry: crate::parse_format("360").ok(),
            ..settings()
        };
        let (plan, out) = typed("\r\ry\r", &given, &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-360k-0000-0007.img");
        assert!(!out.contains("was probed"));
    }

    #[test]
    fn a_device_from_the_command_line_is_not_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(None), fixed(Some(&[9]))]);
        let given = Settings {
            device: Some(1),
            device_given: true,
            ..settings()
        };
        let (plan, out) = typed("\ry\r", &given, &l, tmp.path());
        assert_eq!(file(&plan), "miles-disc-80mb-0000-0009.img");
        assert!(out.contains("Disk: device 1: BIOS 80 fixed 79.8M"));
        // The choice is brief, with what tells disks apart.
        assert_eq!(disk_choice(&l.devices[0]), "0: BIOS 00 (A:) 1.44M, 1.4 MB");
        assert_eq!(
            disk_choice(&l.devices[1]),
            "1: BIOS 80 fixed 79.8M, 79.8 MB, volume 0000-0009"
        );
        // A device from --config only starts the choice there.
        let start = Settings {
            device: Some(1),
            ..settings()
        };
        let (plan, _) = typed("\r\ry\r", &start, &l, tmp.path());
        assert_eq!(plan.unwrap().device, 1);
        // A device the server does not have.
        let missing = Settings {
            device: Some(5),
            device_given: true,
            ..settings()
        };
        let (plan, out) = typed("", &missing, &l, tmp.path());
        assert!(plan.is_none());
        assert!(out.contains("The server has no device 5."));
    }

    #[test]
    fn cancelling_or_declining_plans_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let l = listed(Some("miles"), vec![floppy(Some(&[7]))]);
        for keys in ["\x1b", "\r\x03", "\r\r\x1b", "\r\r\rn\r", "\r\r\r\r"] {
            let (plan, _) = typed(keys, &settings(), &l, tmp.path());
            assert!(plan.is_none(), "{keys:?}");
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    fn image_args(args: &[&str]) -> ImageArgs {
        let cli = crate::resolve(["sprocket", "image", "--ask"].iter().chain(args)).unwrap();
        match cli.command {
            crate::Command::Image(a) => a,
            _ => unreachable!(),
        }
    }

    /// Choose the connection with these keys typed.
    fn connect(keys: &str, args: &mut ImageArgs) -> (bool, String) {
        let (mut user, mut terminal) = memory_pair();
        user.write_all(keys.as_bytes()).unwrap();
        drop(user);
        let mut out = Vec::new();
        let ok = connection(&mut Prompter::new(&mut terminal, &mut out), args).unwrap();
        (ok, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_connection_starts_from_the_options() {
        let mut args = image_args(&["--port", "/dev/ttyS1"]);
        // As if from the environment or the default.
        args.baud = 9600;
        // The port came from the command line; the baud rate is chosen,
        // starting at 9600.
        let (ok, out) = connect(&format!("{RIGHT}\r"), &mut args);
        assert!(ok);
        assert!(out.starts_with("Serial port: /dev/ttyS1 (COM2)\r\n"));
        assert!(out.contains("Baud rate: < 9600 >"));
        assert_eq!(args.baud, 19200);

        let mut args = image_args(&["--port", "/dev/ttyS1", "--baud", "57600"]);
        let (ok, out) = connect("", &mut args);
        assert!(ok);
        assert!(out.contains("Baud rate: 57600\r\n"));

        // An emulator link has no baud rate to choose.
        let mut args = image_args(&["--port", "tcp://127.0.0.1:7000"]);
        let (ok, out) = connect("", &mut args);
        assert!(ok && !out.contains("Baud"));

        let mut args = image_args(&["--port", "/dev/ttyS1"]);
        let (ok, _) = connect("\x1b", &mut args);
        assert!(!ok);
    }

    #[test]
    fn ask_conflicts_with_naming_the_file() {
        let parse = |args: &[&str]| crate::resolve(["sprocket", "image"].iter().chain(args));
        assert!(parse(&["--ask"]).is_ok());
        assert!(parse(&["--ask", "--device", "1", "--format", "720"]).is_ok());
        assert!(parse(&["--ask", "--output", "a.img"]).is_err());
        assert!(parse(&["--ask", "--list"]).is_err());
        assert!(parse(&["--ask", "--yes"]).is_err());
        let a = image_args(&["--device", "1", "--baud", "9600"]);
        assert!(a.given.device && a.given.baud && !a.given.port);
    }

    fn resume_args(args: &[&str]) -> ImageArgs {
        let cli = crate::resolve(["sprocket", "image", "--resume"].iter().chain(args)).unwrap();
        match cli.command {
            crate::Command::Image(a) => a,
            _ => unreachable!(),
        }
    }

    /// An image of 100 units of a floppy, `captured` of them captured and
    /// `failed` failed after them.
    fn candidate(name: &str, captured: u32, failed: u32) -> Candidate {
        use sprocket::imaging::map::{Entry, Host, Map, Mode, Source, State};
        let source = Source {
            device: 0,
            label: "BIOS 00 (A:) 1.44M".to_string(),
            kind: "removable".to_string(),
            unit_size: 512,
            unit_count: 100,
            geometry: Some(sprocket::imaging::map::Geometry {
                cylinders: 80,
                heads: 2,
                sectors: 18,
                first_sector: 1,
            }),
            reported_geometry: None,
            drive_geometry: None,
            bios_drive: Some(0),
            client_platform: "dos".to_string(),
            client_version: "0.7.0".to_string(),
            host: Host::from_name(Some("miles")),
            volumes: None,
            extended_partition: false,
        };
        let mut map = Map::new(source, Mode::Raw);
        let entry = |state| Entry {
            state,
            attempts: 1,
            ..Entry::MISSING
        };
        map.set(0, captured, entry(State::Captured));
        map.set(captured, captured + failed, entry(State::Failed));
        Candidate {
            paths: capture::Paths::new(Path::new(name)),
            counts: map.counts(),
            recoverable: map.recoverable(),
            expected: capture::Expected {
                map_sha256: String::new(),
                image_len: 0,
            },
            map,
        }
    }

    /// Pick with these keys typed; the pick and what was shown.
    fn picked(
        keys: &str,
        candidates: &[Candidate],
        args: &mut ImageArgs,
    ) -> (Option<Pick>, String) {
        let (mut user, mut terminal) = memory_pair();
        user.write_all(keys.as_bytes()).unwrap();
        drop(user);
        let mut out = Vec::new();
        let pick = pick(
            &mut Prompter::new(&mut terminal, &mut out),
            candidates,
            args,
        )
        .unwrap();
        (pick, String::from_utf8(out).unwrap())
    }

    fn pick_of(index: usize, retries: u8, recover: u32) -> Option<Pick> {
        Some(Pick {
            index,
            retries,
            recover,
        })
    }

    #[test]
    fn one_image_is_still_chosen_with_enter() {
        let one = [candidate("miles-disc-1440k-games.img", 40, 0)];
        let mut args = resume_args(&["--port", "/dev/ttyS1", "--baud", "38400"]);
        // Nothing typed: not chosen.
        let (pick, out) = picked("", &one, &mut args);
        assert_eq!(pick, None);
        assert!(
            out.contains("Image to resume: < miles-disc-1440k-games.img: 40 of 100 units (40%) >")
        );
        assert!(out.contains("(cancelled)"));
        let (pick, out) = picked("\r\r\r", &one, &mut args);
        assert_eq!(pick, pick_of(0, 3, 0));
        assert!(out.contains("Imaged from: miles (as the server advertised it), device 0"));
        assert!(out.contains("by geometry 80/2/18"));
        assert!(out.contains("To do: 60 units to read, 0 to reread"));
        // Nothing about the name or the disk is asked.
        assert!(!out.contains("Description") && !out.contains("Disk:"));
    }

    #[test]
    fn images_are_chosen_and_failures_get_a_recovery_pass() {
        let two = [candidate("a.img", 40, 0), candidate("b.img", 90, 10)];
        let mut args = resume_args(&["--port", "/dev/ttyS1"]);
        args.baud = 9600;
        // The second image, a faster baud rate, the default retries and
        // the pass proposed.
        let keys = format!("{RIGHT}\r{RIGHT}\r\r\r");
        let (pick, out) = picked(&keys, &two, &mut args);
        assert_eq!(pick, pick_of(1, 3, 1));
        assert_eq!(args.baud, 19200);
        assert!(out.contains("[2/2]") && out.contains("b.img: 90 of 100 units (90%), 10 failed"));
        assert!(out.contains("Retries per unit, on the server: < 3 >"));
        assert!(out.contains("Recovery passes over failed, suspect and conflicting units: < 1 >"));
        // More passes.
        let mut args = resume_args(&["--port", "/dev/ttyS1", "--baud", "9600"]);
        let (pick, _) = picked(&format!("{RIGHT}\r\r{RIGHT}{RIGHT}\r"), &two, &mut args);
        assert_eq!(pick, pick_of(1, 3, 3));
        // Given on the command line: not asked.
        let mut args = resume_args(&[
            "--port",
            "/dev/ttyS1",
            "--baud",
            "9600",
            "--recover",
            "4",
            "--retries",
            "7",
        ]);
        let (pick, out) = picked("\r", &two, &mut args);
        assert_eq!(pick, pick_of(0, 7, 4));
        assert!(out.contains("Retries per unit: 7\r\n"));
        assert!(out.contains("Recovery passes: 4\r\n"));
    }

    #[test]
    fn retries_start_from_the_options() {
        let one = [candidate("a.img", 40, 0)];
        let mut args = resume_args(&["--port", "/dev/ttyS1", "--baud", "9600"]);
        // As if from the config file: not one offered, so added, and
        // where the choice starts.
        args.retries = 4;
        let (pick, out) = picked("\r\r\r", &one, &mut args);
        assert_eq!(pick, pick_of(0, 4, 0));
        assert!(out.contains("Retries per unit, on the server: < 4 > [5/7]"));
        // Left from 4 is 3; right of 10 wraps to 0.
        let (pick, _) = picked("\r\x1b[D\r\r", &one, &mut args);
        assert_eq!(pick, pick_of(0, 3, 0));
        args.retries = 10;
        let (pick, _) = picked(&format!("\r{RIGHT}\r\r"), &one, &mut args);
        assert_eq!(pick, pick_of(0, 0, 0));
        // Cancelled at the retries.
        let (pick, _) = picked("\r\x1b", &one, &mut args);
        assert_eq!(pick, None);
        // Only the command line's value is used without asking.
        assert!(resume_args(&["--retries", "5"]).given.retries);
        assert!(!resume_args(&[]).given.retries);
        assert!(crate::resolve(["sprocket", "image", "--resume", "--retries", "256"]).is_err());
    }

    #[test]
    fn the_choices_reach_the_capture() {
        let c = candidate("a.img", 40, 0);
        let args = resume_args(&["--retries", "2", "--recover", "1", "--max-units", "4"]);
        let o = resume_options(
            &args,
            &c,
            pick_of(0, 7, 5).unwrap(),
            sprocket::native::session::Options::default(),
        );
        assert_eq!((o.device, o.retries, o.recover, o.max_units), (0, 7, 5, 4));
        assert!(o.strict && !o.new_only && o.geometry.is_none());
        assert_eq!(o.expect, Some(c.expected.clone()));
    }

    #[test]
    fn the_resume_question_says_what_is_left() {
        let c = candidate("b.img", 90, 10);
        let q = resume_question(&c, 1, 9600);
        assert!(q.starts_with("Resume b.img from device 0 (BIOS 00 (A:) 1.44M): read 0 units"));
        assert!(
            q.ends_with(", and reread up to 10 in 1 recovery passes?"),
            "{q}"
        );
        assert!(resume_question(&c, 0, 9600).ends_with(", leaving 10 to reread?"));
        let found = Found {
            complete: 2,
            warnings: vec!["x".to_string()],
            ..Found::default()
        };
        let text = nothing_to_resume(&found);
        assert!(text.contains("2 images are complete") && text.contains("warnings above"));
    }

    #[test]
    fn resume_conflicts_with_choosing_a_new_image() {
        let parse = |args: &[&str]| crate::resolve(["sprocket", "image"].iter().chain(args));
        assert!(parse(&["--resume"]).is_ok());
        assert!(parse(&["--resume", "--port", "/dev/ttyS1", "--baud", "9600"]).is_ok());
        assert!(parse(&["--resume", "--recover", "2", "--retries", "5"]).is_ok());
        for other in [
            &["--ask"][..],
            &["--list"],
            &["--output", "a.img"],
            &["--device", "1"],
            &["--geometry", "80/2/18"],
            &["--format", "720"],
            &["--yes"],
        ] {
            let args: Vec<&str> = ["--resume"].iter().chain(other).copied().collect();
            assert!(parse(&args).is_err(), "{other:?}");
        }
        let a = resume_args(&["--recover", "2"]);
        assert!(a.resume && a.given.recover && a.recover == 2);
        assert!(!resume_args(&[]).given.recover);
    }
}
