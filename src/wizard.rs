// SPDX-License-Identifier: MIT
//! `sprocket image --ask`: image a new disk by answering questions. The
//! port, baud rate and disk are chosen with the arrow keys; the image is
//! named from the machine's name (advertised by the server, or typed), the
//! disk's format or capacity, its volume serial number when it has one
//! usable serial, and a description ([`sprocket::imaging::naming`]).
//!
//! The pieces are kept apart so that a later `--resume` can use them:
//! [`connection`] chooses the port and baud rate, and [`plan`] the disk,
//! its geometry and the name, from a listing taken by the caller.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::Context;

use sprocket::imaging::capture;
use sprocket::imaging::map::Origin;
use sprocket::imaging::naming::{self, Parts, Serial};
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
    pub baud: u32,
}

impl Settings {
    fn of(args: &ImageArgs) -> Self {
        Self {
            device: args.device,
            device_given: args.given.device,
            geometry: args.geometry.or(args.format),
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
        let start = crate::start_question(d, geometry, settings.baud, &path);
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
}
