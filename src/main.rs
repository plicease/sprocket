// SPDX-License-Identifier: MIT
use std::ffi::OsString;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::builder::NonEmptyStringValueParser;
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use sprocket::files::Root;
use sprocket::imaging::capture::{self, Paths};
use sprocket::imaging::map;
use sprocket::native::{self, session};
use sprocket::trace::Trace;
use sprocket::xmodem::{self, Event, RetryReason};
use sprocket::{serve, transport, zmodem};

mod config;
mod wizard;

/// The serial port used when --port is not given.
#[cfg(windows)]
const DEFAULT_PORT: &str = "COM1";
#[cfg(not(windows))]
const DEFAULT_PORT: &str = "/dev/ttyS0";

#[derive(Parser)]
#[command(version, about = "Serial Protocol Rocket")]
struct Cli {
    /// Read options from this TOML file, from the command's own section
    /// ([serve], [client], ...); options given on the command line or in
    /// the environment override it. No file is read without this option
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Send a file to a receiver using a standard serial transfer protocol
    Send(SendArgs),
    /// Serve a directory to a SPROCKET client (native mode, the default) or
    /// to a terminal program (--mode terminal)
    Serve(ServeArgs),
    /// Connect to a SPROCKET server and browse it with ftp-style commands:
    /// get, put, ls, cd, and lls, lcd for this machine
    Client(ClientArgs),
    /// Connect to a SPROCKET server, show what it supports, and ping it
    Hello(HelloArgs),
    /// Image a disk from a SPROCKET server (`SPROCKET SERVER /D` on DOS)
    /// into a raw image, with a progress map and a manifest; run again to
    /// resume. --ask chooses the port, disk and file name interactively
    Image(ImageArgs),
}

#[derive(Args)]
struct ClientArgs {
    /// Serial device, or tcp://HOST:PORT for an emulator link
    #[arg(long, env = "SPROCKET_PORT", default_value = DEFAULT_PORT, value_parser = NonEmptyStringValueParser::new())]
    port: String,

    /// Baud rate (serial devices only); the line is always 8N1, no flow control
    #[arg(long, env = "SPROCKET_BAUD", default_value_t = 9600)]
    baud: u32,

    /// Seconds to keep calling the server before giving up
    #[arg(long, default_value_t = 60)]
    wait: u64,

    /// Initial line editing mode (history, Tab completion, Ctrl-D to quit)
    #[arg(long, value_enum, default_value_t = Switch::On)]
    editing: Switch,

    /// Append a timestamped byte-level trace of the link to FILE
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,
}

#[derive(Args)]
struct SendArgs {
    /// Transfer protocol
    #[arg(long, value_enum, default_value_t = Protocol::Xmodem)]
    protocol: Protocol,

    /// Serial device, or tcp://HOST:PORT for an emulator link
    #[arg(long, env = "SPROCKET_PORT", default_value = DEFAULT_PORT, value_parser = NonEmptyStringValueParser::new())]
    port: String,

    /// Baud rate (serial devices only); the line is always 8N1, no flow control
    #[arg(long, env = "SPROCKET_BAUD", default_value_t = 9600)]
    baud: u32,

    /// Seconds to wait for the receiver to start the transfer
    #[arg(long, default_value_t = 60)]
    wait: u64,

    /// File to send
    file: Option<PathBuf>,

    /// Append a timestamped byte-level trace of the link to FILE
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,
}

#[derive(Args)]
struct ServeArgs {
    /// native: answer a SPROCKET client (`SPROCKET CLIENT`, `sprocket
    /// client`). terminal: an ftp-style prompt for a terminal program, with
    /// downloads by ZMODEM or XMODEM
    #[arg(long, value_enum, default_value_t = Mode::Native)]
    mode: Mode,

    /// Serial device, or tcp://HOST:PORT for an emulator link
    #[arg(long, env = "SPROCKET_PORT", default_value = DEFAULT_PORT, value_parser = NonEmptyStringValueParser::new())]
    port: String,

    /// Baud rate (serial devices only); the line is always 8N1, no flow control
    #[arg(long, env = "SPROCKET_BAUD", default_value_t = 9600)]
    baud: u32,

    /// Directory to serve; nothing outside it is reachable
    #[arg(long)]
    root: Option<PathBuf>,

    /// Accept files from the client (put), and let put -f replace them
    /// (native mode). Without it the directory is read-only
    #[arg(long)]
    writable: bool,

    /// Offer a raw image file as a disk to `sprocket image` (native mode;
    /// may be given more than once)
    #[arg(long, value_name = "FILE")]
    disk: Vec<PathBuf>,

    /// This machine's name, advertised to clients (native mode); `sprocket
    /// image --ask` names images by it. Up to 32 printable characters
    #[arg(long, env = "SPROCKET_NAME", value_parser = NonEmptyStringValueParser::new())]
    name: Option<String>,

    /// Seconds without input before a session returns to the banner
    /// (terminal mode)
    #[arg(long, default_value_t = 600)]
    idle: u64,

    /// Seconds a transfer waits for the receiver to start (terminal mode)
    #[arg(long, default_value_t = 60)]
    wait: u64,

    /// Initial line editing mode for each session (history, Tab completion,
    /// Ctrl-D logout); off suits terminals that send odd keystrokes
    /// (terminal mode)
    #[arg(long, value_enum, default_value_t = Switch::On)]
    editing: Switch,

    /// Append a timestamped byte-level trace of the link to FILE
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Mode {
    Native,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Args)]
struct HelloArgs {
    /// Serial device, or tcp://HOST:PORT for an emulator link
    #[arg(long, env = "SPROCKET_PORT", default_value = DEFAULT_PORT, value_parser = NonEmptyStringValueParser::new())]
    port: String,

    /// Baud rate (serial devices only); the line is always 8N1, no flow control
    #[arg(long, env = "SPROCKET_BAUD", default_value_t = 9600)]
    baud: u32,

    /// Seconds to keep calling the server before giving up
    #[arg(long, default_value_t = 60)]
    wait: u64,

    /// Number of full-size pings to send
    #[arg(long, default_value_t = 3)]
    pings: u32,

    /// Append a timestamped byte-level trace of the link to FILE
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,
}

#[derive(Args)]
struct ImageArgs {
    /// Serial device, or tcp://HOST:PORT for an emulator link
    #[arg(long, env = "SPROCKET_PORT", default_value = DEFAULT_PORT, value_parser = NonEmptyStringValueParser::new())]
    port: String,

    /// Baud rate (serial devices only); the line is always 8N1, no flow control
    #[arg(long, env = "SPROCKET_BAUD", default_value_t = 9600)]
    baud: u32,

    /// Seconds to keep calling the server before giving up
    #[arg(long, default_value_t = 60)]
    wait: u64,

    /// List the server's disks and exit
    #[arg(long, conflicts_with_all = ["device", "output"])]
    list: bool,

    /// Image a new disk interactively: choose the port, baud rate and disk
    /// with the arrow keys, and answer questions that name the image file
    /// in the current directory. Options given on the command line are
    /// used without asking; the environment and --config give the
    /// starting choices
    #[arg(long, conflicts_with_all = ["list", "output", "yes"])]
    ask: bool,

    /// Resume an unfinished image in the current directory, chosen with
    /// the arrow keys from those whose progress maps show units missing or
    /// to be reread. Only when the server advertises the machine name the
    /// map records, and the disk has the same kind, drive, volumes and
    /// fingerprint; anything else is refused with nothing changed. The
    /// port, baud rate, retries per unit and recovery passes are asked
    /// for, starting from the options' values; options given on the command line are used
    /// without asking. The image's device, geometry and name are its own
    #[arg(long, conflicts_with_all = ["ask", "list", "output", "device", "geometry", "format", "mode", "yes"])]
    resume: bool,

    /// Device number to image, from --list
    #[arg(long)]
    device: Option<u8>,

    /// Image file to write: NAME.img, with NAME.img.map and NAME.img.json
    /// beside it. If its map exists, imaging resumes
    #[arg(long, value_name = "NAME.img")]
    output: Option<PathBuf>,

    /// Retries per unit on the server, after a failed read
    #[arg(long, default_value_t = 3)]
    retries: u8,

    /// Most units per request; 0 for as many as fit the payload
    #[arg(long, default_value_t = 0)]
    max_units: usize,

    /// Image by this geometry instead of the device's (a floppy's is
    /// probed from the inserted disk); it must fit the drive's
    #[arg(long, value_name = "C/H/S", value_parser = parse_geometry)]
    geometry: Option<native::storage::Geometry>,

    /// Image by a conventional PC floppy format's geometry: 360 (40/2/9),
    /// 720 (80/2/9), 1200 (80/2/15) or 1440 (80/2/18); also 360k, 720k,
    /// 1.2m and 1.44m. The disk need not really be in that format
    #[arg(long, value_name = "FORMAT", value_parser = parse_format, conflicts_with = "geometry")]
    format: Option<native::storage::Geometry>,

    /// Which units to read. raw reads every unit. allocated reads the
    /// partition table and FATs first, then all but the free clusters of
    /// the disk's FAT volumes, which the image holds as zeros (sparse): it
    /// keeps no deleted files or old contents of free space, and refuses a
    /// disk with anything but FAT on it. A resumed image keeps its own
    /// mode unless this is given; a new one is raw
    #[arg(long, value_enum, value_name = "MODE")]
    mode: Option<ImageMode>,

    /// Once every unit has been read, reread failed, suspect and
    /// conflicting units in up to N passes
    #[arg(long, default_value_t = 0, value_name = "N")]
    recover: u32,

    /// Do not ask: start without confirming, and continue with a disk
    /// that cannot be verified as the one imaged before
    #[arg(long)]
    yes: bool,

    /// Append a timestamped byte-level trace of the link to FILE
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,

    /// Which options were given on the command line, for --ask.
    #[arg(skip)]
    given: Given,
}

/// Options of `image` given on the command line, which `--ask` uses
/// without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Given {
    port: bool,
    baud: bool,
    device: bool,
    recover: bool,
    retries: bool,
}

/// Which units `image` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ImageMode {
    Raw,
    Allocated,
}

impl From<ImageMode> for map::Mode {
    fn from(mode: ImageMode) -> Self {
        match mode {
            ImageMode::Raw => map::Mode::Raw,
            ImageMode::Allocated => map::Mode::Allocated,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Protocol {
    Zmodem,
    Xmodem,
    #[value(name = "xmodem-1k")]
    Xmodem1k,
}

fn main() -> anyhow::Result<()> {
    let cli = match resolve(std::env::args_os()) {
        Ok(cli) => cli,
        Err(e) => match e.downcast_ref::<clap::Error>() {
            Some(e) => e.exit(),
            None => return Err(e),
        },
    };
    match cli.command {
        Command::Send(args) => send(args),
        Command::Serve(args) => serve(args),
        Command::Client(args) => client(args),
        Command::Hello(args) => hello(args),
        Command::Image(args) => image(args),
    }
}

/// The command line as clap checks it without --config: as `Cli` declares
/// it, plus the options that are required unless a config file can give
/// them.
fn strict() -> clap::Command {
    Cli::command()
        .mut_subcommand("send", |c| c.mut_arg("file", |a| a.required(true)))
        .mut_subcommand("serve", |c| c.mut_arg("root", |a| a.required(true)))
        .mut_subcommand("image", |c| {
            c.mut_arg("device", |a| {
                a.required_unless_present_any(["list", "ask", "resume"])
            })
            .mut_arg("output", |a| {
                a.required_unless_present_any(["list", "ask", "resume"])
            })
        })
}

/// Parse the command line, and the file given by --config if any. Errors
/// in the command line, or an option missing from both, are clap errors.
fn resolve<I, T>(args: I) -> anyhow::Result<Cli>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    // Without --config, parse exactly as if there were no config files.
    let matches = match Cli::command().try_get_matches_from(&args) {
        Ok(m) if m.get_one::<PathBuf>("config").is_some() => m,
        _ => strict().try_get_matches_from(&args)?,
    };
    let mut cli = Cli::from_arg_matches(&matches)?;
    if let (Command::Image(a), Some(("image", sub))) = (&mut cli.command, matches.subcommand()) {
        let given = |id: &str| sub.value_source(id) == Some(clap::parser::ValueSource::CommandLine);
        a.given = Given {
            port: given("port"),
            baud: given("baud"),
            device: given("device"),
            recover: given("recover"),
            retries: given("retries"),
        };
    }
    let Some(path) = cli.config.clone() else {
        return Ok(cli);
    };
    let file = config::load(&path)?;
    let (name, sub) = matches.subcommand().expect("a subcommand is required");
    config::apply(&mut cli.command, sub, file)
        .with_context(|| format!("config {}", path.display()))?;

    let missing = |what: &str, key: &str| -> anyhow::Error {
        let mut cmd = strict();
        cmd.build();
        let cmd = cmd.find_subcommand_mut(name).expect("subcommand");
        cmd.error(
            ErrorKind::MissingRequiredArgument,
            format!(
                "{what} is required, on the command line or as {key} in [{name}] of {}",
                path.display()
            ),
        )
        .into()
    };
    match &cli.command {
        Command::Send(a) if a.file.is_none() => return Err(missing("FILE", "file")),
        Command::Serve(a) if a.root.is_none() => return Err(missing("--root", "root")),
        Command::Image(a) if !a.list && !a.ask && !a.resume && a.device.is_none() => {
            return Err(missing("--device (or --list)", "device"));
        }
        Command::Image(a) if !a.list && !a.ask && !a.resume && a.output.is_none() => {
            return Err(missing("--output (or --list)", "output"));
        }
        _ => {}
    }
    Ok(cli)
}

fn open_trace(path: Option<&PathBuf>, command: &str) -> anyhow::Result<Option<Trace>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let trace =
        Trace::create(path).with_context(|| format!("cannot open trace {}", path.display()))?;
    trace.note(&format!("sprocket {} {command}", env!("CARGO_PKG_VERSION")));
    Ok(Some(trace))
}

/// Open the link, recording its traffic when tracing.
fn open_link(
    port: &str,
    baud: u32,
    trace: Option<&Trace>,
) -> io::Result<Box<dyn transport::Transport>> {
    let link = transport::open(port, baud)?;
    Ok(match trace {
        Some(trace) => {
            trace.note(&format!("opened {port} at {baud} 8N1"));
            trace.wrap(link)
        }
        None => link,
    })
}

/// Options that only native mode takes, however they were given.
fn check_serve(args: &ServeArgs) -> anyhow::Result<()> {
    if args.writable && args.mode == Mode::Terminal {
        anyhow::bail!("--writable needs --mode native; terminal mode is always read-only");
    }
    if !args.disk.is_empty() && args.mode == Mode::Terminal {
        anyhow::bail!("--disk needs --mode native");
    }
    if let Some(name) = &args.name {
        if args.mode == Mode::Terminal {
            anyhow::bail!("--name needs --mode native");
        }
        if name.len() > native::session::MAX_NAME_LEN
            || !name.bytes().all(|b| (0x20..0x7f).contains(&b))
            || name.trim().is_empty()
        {
            anyhow::bail!(
                "--name {name:?} is not usable: give 1 to {} printable ASCII characters",
                native::session::MAX_NAME_LEN
            );
        }
    }
    Ok(())
}

fn serve(args: ServeArgs) -> anyhow::Result<()> {
    check_serve(&args)?;
    let mut disks: Vec<std::sync::Arc<dyn native::disk::Disk>> = Vec::new();
    for path in &args.disk {
        let disk = native::disk::ImageDisk::open(path, None)
            .with_context(|| format!("cannot offer {}", path.display()))?;
        disks.push(std::sync::Arc::new(disk));
    }
    let root_path = args.root.as_ref().expect("checked by resolve");
    let root =
        Root::new(root_path).with_context(|| format!("cannot serve {}", root_path.display()))?;
    let trace = open_trace(args.trace.as_ref(), "serve")?;
    // Host log messages go to stderr and, when tracing, into the trace.
    let mut log = |msg: &str| {
        eprintln!("{msg}");
        if let Some(trace) = &trace {
            trace.note(msg);
        }
    };
    let options = serve::Options {
        idle_timeout: Duration::from_secs(args.idle),
        start_timeout: Duration::from_secs(args.wait),
        editing: args.editing == Switch::On,
    };
    let native = native::server::Options {
        writable: args.writable,
        disks,
        name: args.name.clone(),
        ..native::server::Options::default()
    };
    let what = match (args.mode, args.writable) {
        (Mode::Terminal, _) => "to a terminal program",
        (Mode::Native, false) => "to SPROCKET clients, read-only",
        (Mode::Native, true) => "to SPROCKET clients, writable",
    };
    log(&format!(
        "serving {} {what} on {} ({} 8N1, no flow control); press Ctrl-C to stop",
        root.path().display(),
        args.port,
        args.baud
    ));
    if let (Some(name), Mode::Native) = (&args.name, args.mode) {
        log(&format!("telling clients this machine is {name}"));
    }
    // Keep serving across emulator restarts and dropped TCP links.
    loop {
        match open_link(&args.port, args.baud, trace.as_ref()) {
            Ok(mut link) => {
                log(&format!("connected to {}", args.port));
                let result = match args.mode {
                    Mode::Terminal => serve::run(link.as_mut(), &root, &options, &mut log),
                    Mode::Native => native::server::run(link.as_mut(), &root, &native, &mut log),
                };
                if let Err(e) = result {
                    log(&format!("connection lost: {e}"));
                }
            }
            Err(e) => log(&format!("cannot open {}: {e}", args.port)),
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn client(args: ClientArgs) -> anyhow::Result<()> {
    let trace = open_trace(args.trace.as_ref(), "client")?;
    let mut link = open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;
    let note = |msg: &str| {
        if let Some(trace) = &trace {
            trace.note(msg);
        }
    };
    let options = session::Options {
        baud: args.baud,
        wait: Duration::from_secs(args.wait),
        ..session::Options::default()
    };
    eprintln!(
        "calling the server on {}; waiting up to {}s",
        args.port, args.wait
    );
    let observer = |event: &native::link::Event| {
        if let native::link::Event::Retransmit { seq, attempt } = event
            && *seq != 0
        {
            note(&format!("retransmitting request {seq} (attempt {attempt})"));
        }
    };
    let session = session::Session::connect(link.as_mut(), &options, observer)
        .context("cannot start a session")?;
    let local = std::env::current_dir().context("cannot find the current directory")?;
    let options = sprocket::client::Options {
        editing: args.editing == Switch::On,
    };
    let mut terminal = sprocket::terminal::Terminal::new().context("cannot set up the terminal")?;
    let result = sprocket::client::run(&mut terminal, session, &local, &options);
    drop(terminal);
    if let Err(e) = &result {
        note(&format!("{e:#}"));
    }
    result
}

fn hello(args: HelloArgs) -> anyhow::Result<()> {
    let trace = open_trace(args.trace.as_ref(), "hello")?;
    let mut link = open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;
    let log = |msg: &str| {
        eprintln!("{msg}");
        if let Some(trace) = &trace {
            trace.note(msg);
        }
    };
    let options = session::Options {
        baud: args.baud,
        wait: Duration::from_secs(args.wait),
        ..session::Options::default()
    };
    eprintln!(
        "calling the server on {}; waiting up to {}s",
        args.port, args.wait
    );
    let result = hello_session(&args, link.as_mut(), &options, &log);
    if let Err(e) = &result
        && let Some(trace) = &trace
    {
        trace.note(&format!("{e:#}"));
    }
    result
}

fn hello_session(
    args: &HelloArgs,
    link: &mut dyn transport::Transport,
    options: &session::Options,
    log: &dyn Fn(&str),
) -> anyhow::Result<()> {
    let observer = |event: &native::link::Event| {
        use native::link::Event;
        match event {
            // Seq 0 is the HELLO, repeated until the server answers.
            Event::Retransmit { seq: 0, .. } | Event::Pending { .. } => {}
            Event::Retransmit { seq, attempt } => {
                log(&format!("retransmitting request {seq} (attempt {attempt})"))
            }
            Event::Ignored(frame) => log(&format!(
                "ignored frame type {:#04x} session {:#06x} seq {}",
                frame.kind, frame.session, frame.seq
            )),
            Event::Discarded(reason) => log(&format!("dropped a frame: {reason}")),
        }
    };
    let mut session =
        session::Session::connect(link, options, observer).context("cannot start a session")?;
    let client = session.client().clone();
    println!(
        "session {:04x}: server {} on {}, protocol {}.{}",
        session.session_id(),
        if client.version.is_empty() {
            "(no version)"
        } else {
            &client.version
        },
        client.platform,
        client.major,
        client.minor,
    );
    println!(
        "max payload: server {} bytes, negotiated {} bytes",
        client.max_payload,
        session.max_payload()
    );
    println!("capabilities: {}", client.capabilities);
    match &client.name {
        Some(name) => println!("machine name: {name}"),
        None => println!("machine name: (none advertised)"),
    }

    // Every byte value, so escaping is exercised in both directions.
    let data: Vec<u8> = (0..session.max_payload()).map(|i| i as u8).collect();
    for n in 1..=args.pings {
        let rtt = session
            .ping(&data)
            .with_context(|| format!("ping {n} failed"))?;
        println!(
            "ping {n}: {} bytes each way in {:.3}s",
            data.len(),
            rtt.as_secs_f64()
        );
    }
    session.close().context("CLOSE failed")?;
    println!("session closed");
    Ok(())
}

fn image(args: ImageArgs) -> anyhow::Result<()> {
    if args.ask {
        return wizard::run(args);
    }
    if args.resume {
        return wizard::resume(args);
    }
    let trace = open_trace(args.trace.as_ref(), "image")?;
    let mut link = open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;
    let options = image_session(&args);
    eprintln!(
        "calling the server on {}; waiting up to {}s",
        args.port, args.wait
    );
    let listed = list_disks(link.as_mut(), &options)?;
    let (Some(device), Some(output)) = (args.device, args.output.as_ref()) else {
        if listed.devices.is_empty() {
            println!("the server offers no disks");
        }
        for d in &listed.devices {
            println!("{}", describe_disk(d));
        }
        return Ok(());
    };
    let d = listed
        .devices
        .iter()
        .find(|d| d.device == device)
        .with_context(|| format!("the server has no device {device}; see --list"))?;
    let paths = Paths::new(output);
    let mut geometry = args.geometry.or(args.format);
    if !paths.map.exists() {
        if paths.image.exists() {
            anyhow::bail!(
                "{} exists and has no progress map; refusing to overwrite it",
                paths.image.display()
            );
        }
        geometry = confirm_start(d, &args, &paths.image)?;
    }
    let capture_options = capture::Options {
        device,
        geometry,
        session: session::Options {
            previous_session: Some(listed.session),
            ..options
        },
        ..capture_settings(&args)
    };
    run_capture(
        link.as_mut(),
        output,
        &capture_options,
        args.yes,
        trace.as_ref(),
    )
}

/// Session settings for `image`.
fn image_session(args: &ImageArgs) -> session::Options {
    session::Options {
        baud: args.baud,
        wait: Duration::from_secs(args.wait),
        ..session::Options::default()
    }
}

/// Capture settings from `image`'s options, before the device, geometry
/// and session are known.
fn capture_settings(args: &ImageArgs) -> capture::Options {
    capture::Options {
        retries: args.retries,
        max_units: args.max_units,
        recover: args.recover,
        mode: args.mode.map(Into::into),
        ..capture::Options::default()
    }
}

/// Whether a disk's geometry was probed by the client (a floppy's is
/// probed from the inserted disk), and so may be wrong.
fn probed(d: &native::storage::Descriptor) -> bool {
    d.kind == native::storage::DiskKind::Removable && d.chs()
}

/// The question that starts imaging `d` by `chosen` (the operator's
/// geometry, if any) into `into`.
fn start_question(
    d: &native::storage::Descriptor,
    chosen: Option<native::storage::Geometry>,
    mode: Option<ImageMode>,
    baud: u32,
    into: &std::path::Path,
) -> String {
    let geometry = chosen.or(d.geometry.filter(|_| d.chs()));
    let units = chosen.map_or(u64::from(d.unit_count), |g| u64::from(g.units()));
    let bytes = units * u64::from(d.unit_size);
    let wire = bytes * 10 / u64::from(baud.max(1));
    let by = geometry.map_or(String::new(), |g| {
        format!(
            " by geometry {}/{}/{}{}",
            g.cylinders,
            g.heads,
            g.sectors,
            if probed(d) && chosen.is_none() {
                " (probed from the inserted disk)"
            } else {
                ""
            }
        )
    });
    let (what, full) = match mode {
        Some(ImageMode::Allocated) => ("the allocated clusters of ", " if every cluster is in use"),
        _ => ("", ""),
    };
    format!(
        "image {what}device {} ({}, {}){by} into {} (at least {} on the wire at {baud} \
         baud{full})?",
        d.device,
        d.label,
        size(bytes),
        into.display(),
        duration(wire),
    )
}

/// Confirm imaging `d` into a new image, choosing the geometry where the
/// client probed it; returns the operator's geometry, if any.
fn confirm_start(
    d: &native::storage::Descriptor,
    args: &ImageArgs,
    into: &std::path::Path,
) -> anyhow::Result<Option<native::storage::Geometry>> {
    // A floppy's geometry is probed by the client, and can be wrong:
    // unless the operator gave one, propose it and let them choose.
    let given = args.geometry.or(args.format);
    if probed(d) && given.is_none() && args.yes {
        let g = d.geometry.expect("probed geometry");
        anyhow::bail!(
            "the geometry of {}, {}/{}/{}, was probed from the inserted disk and may be \
             wrong; check it, and give it with --format or --geometry to image without asking",
            d.label,
            g.cylinders,
            g.heads,
            g.sectors
        );
    }
    let mut chosen = given;
    loop {
        let prompt = start_question(d, chosen, args.mode, args.baud, into);
        if args.yes {
            return Ok(chosen);
        }
        if !probed(d) || chosen.is_some() {
            if !ask(&prompt) {
                anyhow::bail!("not started");
            }
            return Ok(chosen);
        }
        match ask_geometry(&prompt) {
            Some(Choice::Yes) => return Ok(chosen),
            Some(Choice::Geometry(g)) => chosen = Some(g),
            None => anyhow::bail!("not started"),
        }
    }
}

/// The `done/total units (N%), F failed` line a capture redraws in place
/// on a terminal, at most once every `every`, and draws once more when the
/// capture ends.
struct ProgressLine<W: Write> {
    out: W,
    every: Duration,
    shown: std::time::Instant,
    /// What the line shows now, if the cursor is still on it.
    drawn: Option<String>,
    /// The counts of the latest progress event, drawn or not.
    last: Option<map::Counts>,
}

impl<W: Write> ProgressLine<W> {
    fn new(out: W, every: Duration, now: std::time::Instant) -> Self {
        ProgressLine {
            out,
            every,
            shown: now,
            drawn: None,
            last: None,
        }
    }

    fn text(counts: &map::Counts) -> String {
        let total = counts.captured + counts.missing + counts.failed + counts.skipped;
        // As in the --resume list: failed units are not done, skipped ones
        // are. Rounded down, so only a run with every unit captured or
        // skipped shows 100%.
        let done = counts.captured + counts.skipped;
        format!(
            "{done}/{total} units ({}%), {} failed",
            (done * 100).checked_div(total).unwrap_or(100),
            counts.failed
        )
    }

    fn draw(&mut self, counts: &map::Counts) {
        let text = Self::text(counts);
        if self.drawn.as_deref() != Some(text.as_str()) {
            // Spaces over whatever is left of a longer line drawn before.
            let width = self.drawn.as_ref().map_or(0, |drawn| drawn.len());
            let _ = write!(self.out, "\r{text:<width$}");
            let _ = self.out.flush();
            self.drawn = Some(text);
        }
    }

    /// Note new counts, drawing them if the line was not drawn recently.
    fn update(&mut self, counts: &map::Counts, now: std::time::Instant) {
        self.last = Some(*counts);
        if now.duration_since(self.shown) >= self.every {
            self.draw(counts);
            self.shown = now;
        }
    }

    /// End the line, so that other text starts on a line of its own.
    fn break_line(&mut self) {
        if self.drawn.take().is_some() {
            let _ = writeln!(self.out);
            let _ = self.out.flush();
        }
    }

    /// Draw the final counts whatever the interval (`counts`, or else the
    /// latest seen), then end the line. Nothing is drawn if the capture
    /// reported no progress at all.
    fn finish(&mut self, counts: Option<&map::Counts>) {
        if let Some(counts) = counts.or(self.last.as_ref()).copied()
            && self.last.is_some()
        {
            self.draw(&counts);
        }
        self.break_line();
    }
}

/// Run a capture with progress on standard error, and report how it
/// ended. Questions about the disk are asked on the terminal, or answered
/// yes with `yes`.
fn run_capture(
    link: &mut dyn transport::Transport,
    output: &std::path::Path,
    capture_options: &capture::Options,
    yes: bool,
    trace: Option<&Trace>,
) -> anyhow::Result<()> {
    let mut confirm = |q: &capture::Question| {
        if yes {
            eprintln!("warning: {q}; continuing (--yes)");
            return true;
        }
        ask(&format!("{q}. Continue?"))
    };
    let mut progress = io::stderr().is_terminal().then(|| {
        ProgressLine::new(
            io::stderr(),
            Duration::from_millis(250),
            std::time::Instant::now(),
        )
    });
    let mut events = |e: &capture::Event| {
        let mut line = |text: &str| {
            if let Some(progress) = progress.as_mut() {
                progress.break_line();
            }
            eprintln!("{text}");
            if let Some(trace) = trace {
                trace.note(text);
            }
        };
        match e {
            capture::Event::Started {
                source,
                resumed,
                counts,
                units_per_read,
            } => line(&format!(
                "{} {}: {} of {} units captured, up to {units_per_read} per request",
                if *resumed { "resuming" } else { "imaging" },
                source.label,
                counts.captured,
                source.unit_count
            )),
            capture::Event::UnitFailed { unit, code } => {
                line(&format!("unit {unit} could not be read (code {code:#06x})"))
            }
            capture::Event::LinkLost(why) => line(&format!("{why}; restarting the link")),
            capture::Event::CheckingPlan { units } => line(&format!(
                "allocated mode: reading the {units} units of partition tables, boot sectors \
                 and FATs again, to check they are unchanged"
            )),
            capture::Event::Planning => {
                line("allocated mode: reading the partition table and FATs to find free clusters")
            }
            capture::Event::Planned { volumes, skipped } => {
                for v in volumes {
                    line(&format!("found {}", v.describe()));
                }
                line(&format!(
                    "skipping {skipped} units of free clusters; they will read as zeros"
                ));
            }
            capture::Event::Recovering { pass, units } => line(&format!(
                "recovery pass {pass}: rereading {units} failed, suspect or conflicting units"
            )),
            capture::Event::Recovered { unit } => line(&format!("unit {unit} was read")),
            capture::Event::RereadFailed { unit, code } => line(&format!(
                "unit {unit} could not be read again (code {code:#06x}); keeping the data read before"
            )),
            capture::Event::Conflict { unit } => line(&format!(
                "unit {unit} read differently than before; both are kept"
            )),
            capture::Event::Progress { counts } => {
                if let Some(progress) = progress.as_mut() {
                    progress.update(counts, std::time::Instant::now());
                }
            }
        }
    };
    let result = capture::capture(link, output, capture_options, &mut confirm, &mut events);
    if let Some(progress) = progress.as_mut() {
        progress.finish(result.as_ref().ok().map(|summary| &summary.counts));
    }
    let summary = match result {
        Ok(summary) => summary,
        Err(e) => {
            if let Some(trace) = trace {
                trace.note(&format!("{e}"));
            }
            return Err(e.into());
        }
    };
    let c = summary.counts;
    if summary.complete {
        println!("image complete: {} units captured", c.captured);
    } else {
        println!(
            "image incomplete: {} units captured, {} failed, {} missing",
            c.captured, c.failed, c.missing
        );
    }
    if c.suspect > 0 {
        println!(
            "{} units were read with a warning from the server (suspect)",
            c.suspect
        );
    }
    if c.conflicting > 0 {
        println!(
            "{} units read differently on different reads (conflicting; see {})",
            c.conflicting,
            summary.paths.reads.display()
        );
    }
    if summary.mode == map::Mode::Allocated {
        let stored = fs::metadata(&summary.paths.image)
            .ok()
            .and_then(|m| stored_bytes(&m));
        println!("{}", savings(&c, summary.unit_size, stored));
    }
    println!(
        "wrote {}, {} and {}",
        summary.paths.image.display(),
        summary.paths.map.display(),
        summary.paths.manifest.display()
    );
    Ok(())
}

/// What allocated mode saved: the units skipped, of all, and the space the
/// image takes on the host's disk, if known (`stored`, in bytes).
fn savings(c: &map::Counts, unit_size: u16, stored: Option<u64>) -> String {
    let units = c.captured + c.missing + c.failed + c.skipped;
    let unit = u64::from(unit_size);
    let mut text = format!(
        "allocated mode: {} of {units} units were free clusters, not read ({}, {}% of {})",
        c.skipped,
        size(c.skipped * unit),
        (c.skipped * 100).checked_div(units).unwrap_or(0),
        size(units * unit)
    );
    if let Some(stored) = stored {
        text.push_str(&format!("; the image takes {} on disk", size(stored)));
    }
    text
}

/// The space a file takes on its filesystem, where the platform says.
fn stored_bytes(meta: &fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.blocks() * 512)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// What a server said in a session of its own: its disks, itself, and the
/// session's ID.
struct Listed {
    devices: Vec<native::storage::Descriptor>,
    client: session::ClientInfo,
    session: u16,
}

/// The server's disks, from a session of its own.
fn list_disks(
    link: &mut dyn transport::Transport,
    options: &session::Options,
) -> anyhow::Result<Listed> {
    let mut session =
        session::Session::connect(link, options, |_| {}).context("cannot start a session")?;
    if !session.has_storage() {
        anyhow::bail!("the server offers no disks (on DOS, start it with SPROCKET SERVER /D)");
    }
    let devices = session.storage_list().context("cannot list disks")?;
    let client = session.client().clone();
    let id = session.session_id();
    session.close().context("CLOSE failed")?;
    Ok(Listed {
        devices,
        client,
        session: id,
    })
}

fn describe_disk(d: &native::storage::Descriptor) -> String {
    use native::storage::DiskKind;
    let kind = match d.kind {
        DiskKind::Removable => "removable",
        DiskKind::Fixed => "fixed",
        _ => "unknown kind",
    };
    let mut text = format!(
        "device {}: {}, {kind}, {} units of {} bytes ({})",
        d.device,
        if d.label.is_empty() {
            "(no label)"
        } else {
            &d.label
        },
        d.unit_count,
        d.unit_size,
        size(d.capacity())
    );
    if let Some(g) = d.geometry.filter(|_| d.chs()) {
        text.push_str(&format!(", CHS {}/{}/{}", g.cylinders, g.heads, g.sectors));
    }
    if let Some(g) = d.drive_geometry() {
        text.push_str(&format!(
            ", drive {}/{}/{}",
            g.cylinders, g.heads, g.sectors
        ));
    }
    if let Some(v) = d.volumes() {
        text.push_str(&format!(", {}", v.summary()));
    }
    text
}

/// The conventional IBM PC floppy formats, for --format: names and
/// geometry.
const FLOPPY_FORMATS: [(&[&str], u16, u8, u8); 4] = [
    (&["360", "360k", "360kb", "360kib"], 40, 2, 9),
    (&["720", "720k", "720kb", "720kib"], 80, 2, 9),
    (&["1200", "1.2m", "1.2mb", "1.2mib", "1200k"], 80, 2, 15),
    (&["1440", "1.44m", "1.44mb", "1.44mib", "1440k"], 80, 2, 18),
];

/// A floppy format's name, as for --format.
fn parse_format(text: &str) -> Result<native::storage::Geometry, String> {
    let name = text.trim().to_ascii_lowercase();
    FLOPPY_FORMATS
        .iter()
        .find(|f| f.0.contains(&name.as_str()))
        .map(
            |&(_, cylinders, heads, sectors)| native::storage::Geometry {
                cylinders,
                heads,
                sectors,
                first_sector: 1,
            },
        )
        .ok_or_else(|| format!("unknown format {text:?}; expected 360, 720, 1200 or 1440"))
}

/// An answer to the geometry prompt.
enum Choice {
    Yes,
    Geometry(native::storage::Geometry),
}

/// Ask whether to image by a proposed geometry, taking a format name or
/// C/H/S instead of yes; `None` for no.
fn ask_geometry(prompt: &str) -> Option<Choice> {
    let options = "[y/N, or 360, 720, 1.2m, 1.44m or C/H/S for another geometry]";
    if !io::stdin().is_terminal() {
        eprintln!("{prompt} {options} no (not a terminal; use --yes)");
        return None;
    }
    loop {
        eprint!("{prompt} {options} ");
        let _ = io::stderr().flush();
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).unwrap_or(0) == 0 {
            return None;
        }
        let answer = answer.trim();
        match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" => return Some(Choice::Yes),
            "" | "n" | "no" => return None,
            _ => {}
        }
        match parse_format(answer).or_else(|_| parse_geometry(answer)) {
            Ok(g) => return Some(Choice::Geometry(g)),
            Err(_) => eprintln!("not understood: {answer:?}"),
        }
    }
}

/// `C/H/S`, as for --geometry.
fn parse_geometry(text: &str) -> Result<native::storage::Geometry, String> {
    let parts: Vec<&str> = text.split('/').collect();
    let [c, h, s] = parts[..] else {
        return Err("expected cylinders/heads/sectors, such as 80/2/18".to_string());
    };
    let number = |what: &str, v: &str| format!("bad {what} {v:?}");
    Ok(native::storage::Geometry {
        cylinders: c.parse().map_err(|_| number("cylinders", c))?,
        heads: h.parse().map_err(|_| number("heads", h))?,
        sectors: s.parse().map_err(|_| number("sectors", s))?,
        first_sector: 1,
    })
}

/// A byte count for people: KB below a megabyte, MB above.
fn size(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Seconds as hours and minutes.
fn duration(secs: u64) -> String {
    match (secs / 3600, secs % 3600 / 60) {
        (0, 0) => format!("{secs}s"),
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h {m:02}m"),
    }
}

/// Ask a yes/no question on the terminal; no when there is no terminal.
fn ask(prompt: &str) -> bool {
    if !io::stdin().is_terminal() {
        eprintln!("{prompt} [y/N] no (not a terminal; use --yes)");
        return false;
    }
    eprint!("{prompt} [y/N] ");
    let _ = io::stderr().flush();
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).is_ok()
        && matches!(answer.trim(), "y" | "Y" | "yes" | "YES" | "Yes")
}

fn send(args: SendArgs) -> anyhow::Result<()> {
    let file = args.file.as_ref().expect("checked by resolve");
    let data = fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    let trace = open_trace(args.trace.as_ref(), &format!("send {}", file.display()))?;
    let mut link = open_link(&args.port, args.baud, trace.as_ref())
        .with_context(|| format!("cannot open {}", args.port))?;

    let result = if args.protocol == Protocol::Zmodem {
        send_zmodem(&args, link.as_mut(), &data)
    } else {
        send_xmodem(&args, link.as_mut(), &data)
    };
    if let Some(trace) = &trace {
        match &result {
            Ok(()) => trace.note("transfer complete"),
            Err(e) => trace.note(&format!("{e:#}")),
        }
    }
    result
}

fn send_xmodem(
    args: &SendArgs,
    link: &mut dyn transport::Transport,
    data: &[u8],
) -> anyhow::Result<()> {
    let variant = match args.protocol {
        Protocol::Xmodem1k => xmodem::Variant::Xmodem1k,
        _ => xmodem::Variant::Xmodem,
    };
    let options = xmodem::Options {
        start_timeout: Duration::from_secs(args.wait),
        ..xmodem::Options::new(variant)
    };

    eprintln!(
        "sending {} ({} bytes) on {}; waiting up to {}s for the receiver to start",
        args.file.as_ref().expect("checked by resolve").display(),
        data.len(),
        args.port,
        args.wait,
    );

    let tty = io::stderr().is_terminal();
    let mut mid_line = false;
    let summary = xmodem::send(link, data, &options, |event| match *event {
        Event::Started {
            checksum,
            block_size,
        } => {
            eprintln!("receiver started: {checksum}, {block_size}-byte blocks");
            if variant == xmodem::Variant::Xmodem1k && block_size != 1024 {
                eprintln!("note: receiver did not request CRC; using 128-byte blocks");
            }
        }
        Event::BlockAcked { sent, total, .. } if tty => {
            let percent = (sent * 100).checked_div(total).unwrap_or(100);
            eprint!("\r{sent}/{total} bytes ({percent}%)");
            let _ = io::stderr().flush();
            mid_line = true;
        }
        Event::BlockAcked { .. } => {}
        Event::Retry { block, reason } => {
            if mid_line {
                eprintln!();
                mid_line = false;
            }
            let what = if block == 0 {
                "EOT".to_string()
            } else {
                format!("block {block}")
            };
            let why = match reason {
                RetryReason::Nak => "NAK",
                RetryReason::Timeout => "timeout",
                RetryReason::StartRequest => "receiver repeated its start request",
            };
            eprintln!("retrying {what} ({why})");
        }
    });
    if mid_line {
        eprintln!();
    }
    let summary = summary.context("XMODEM transfer failed")?;

    eprintln!(
        "transfer complete: {} bytes in {} blocks, {}",
        summary.bytes, summary.blocks, summary.checksum
    );
    if summary.padding > 0 {
        eprintln!(
            "note: the final block was padded with {} SUB (0x1A) bytes; the received file \
             will be {} bytes. The original is exactly {} bytes; truncate before use if needed.",
            summary.padding,
            summary.bytes + summary.padding,
            summary.bytes,
        );
    }
    eprintln!(
        "note: XMODEM acknowledgements do not prove the saved file is byte-identical; verify on the receiver."
    );
    Ok(())
}

fn send_zmodem(
    args: &SendArgs,
    link: &mut dyn transport::Transport,
    data: &[u8],
) -> anyhow::Result<()> {
    let file = args.file.as_ref().expect("checked by resolve");
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let options = zmodem::Options {
        start_timeout: Duration::from_secs(args.wait),
        ..zmodem::Options::default()
    };
    eprintln!(
        "sending {} ({} bytes) by ZMODEM on {}; waiting up to {}s for the receiver",
        file.display(),
        data.len(),
        args.port,
        args.wait,
    );
    let tty = io::stderr().is_terminal();
    let modified = fs::metadata(file).and_then(|m| m.modified()).ok();
    let summary = zmodem::send(
        link,
        &zmodem::wire_name(&name),
        data,
        modified,
        &options,
        |event| {
            let zmodem::Event::Progress { sent, total } = *event;
            if tty {
                let percent = (sent * 100).checked_div(total).unwrap_or(100);
                eprint!("\r{sent}/{total} bytes ({percent}%)");
                let _ = io::stderr().flush();
            }
        },
    );
    if tty {
        eprintln!();
    }
    if let Err(zmodem::Error::Skipped) = &summary {
        eprintln!("note: {}", zmodem::SKIP_HINT);
    }
    let summary = summary.context("ZMODEM transfer failed")?;
    eprintln!("transfer complete: {} bytes", summary.bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chs(g: native::storage::Geometry) -> (u16, u8, u8) {
        (g.cylinders, g.heads, g.sectors)
    }

    fn counts(captured: u64, missing: u64, failed: u64) -> map::Counts {
        map::Counts {
            captured,
            missing,
            failed,
            ..Default::default()
        }
    }

    fn progress_line() -> (ProgressLine<Vec<u8>>, std::time::Instant) {
        let start = std::time::Instant::now();
        (
            ProgressLine::new(Vec::new(), Duration::from_millis(250), start),
            start,
        )
    }

    fn shown(progress: &ProgressLine<Vec<u8>>) -> &str {
        std::str::from_utf8(&progress.out).unwrap()
    }

    #[test]
    fn progress_is_throttled() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(1, 9, 0), start);
        assert_eq!(shown(&progress), "");
        progress.update(&counts(2, 8, 0), start + Duration::from_millis(250));
        progress.update(&counts(3, 7, 0), start + Duration::from_millis(300));
        assert_eq!(shown(&progress), "\r2/10 units (20%), 0 failed");
    }

    #[test]
    fn final_progress_is_drawn_before_the_next_interval() {
        let (mut progress, start) = progress_line();
        let at = start + Duration::from_secs(1);
        progress.update(&counts(59391, 1, 0), at);
        progress.update(&counts(59392, 0, 0), at + Duration::from_millis(10));
        assert_eq!(shown(&progress), "\r59391/59392 units (99%), 0 failed");
        progress.finish(Some(&counts(59392, 0, 0)));
        assert_eq!(
            shown(&progress),
            "\r59391/59392 units (99%), 0 failed\r59392/59392 units (100%), 0 failed\n"
        );
    }

    #[test]
    fn final_progress_is_not_drawn_twice() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(10, 0, 0), start + Duration::from_secs(1));
        progress.finish(Some(&counts(10, 0, 0)));
        assert_eq!(shown(&progress), "\r10/10 units (100%), 0 failed\n");
    }

    #[test]
    fn final_progress_after_other_output_starts_a_new_line() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(5, 5, 0), start + Duration::from_secs(1));
        progress.break_line();
        progress.finish(Some(&counts(9, 0, 1)));
        assert_eq!(
            shown(&progress),
            "\r5/10 units (50%), 0 failed\n\r9/10 units (90%), 1 failed\n"
        );
    }

    #[test]
    fn incomplete_capture_never_shows_100_percent() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(998, 2, 0), start);
        progress.finish(Some(&counts(999, 1, 0)));
        assert_eq!(shown(&progress), "\r999/1000 units (99%), 0 failed\n");
    }

    #[test]
    fn a_shorter_line_covers_the_longer_one() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(90, 0, 10), start + Duration::from_secs(1));
        progress.update(&counts(91, 0, 9), start + Duration::from_secs(2));
        progress.finish(Some(&counts(91, 0, 9)));
        assert_eq!(
            shown(&progress),
            "\r90/100 units (90%), 10 failed\r91/100 units (91%), 9 failed \n"
        );
    }

    #[test]
    fn failed_units_are_not_done() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(999, 0, 1), start + Duration::from_secs(1));
        progress.finish(Some(&counts(999, 0, 1)));
        assert_eq!(shown(&progress), "\r999/1000 units (99%), 1 failed\n");
    }

    #[test]
    fn skipped_units_are_done() {
        let (mut progress, _) = progress_line();
        progress.last = Some(counts(8, 0, 0));
        progress.finish(Some(&map::Counts {
            skipped: 2,
            ..counts(8, 0, 0)
        }));
        assert_eq!(shown(&progress), "\r10/10 units (100%), 0 failed\n");
    }

    #[test]
    fn failed_capture_shows_the_latest_counts() {
        let (mut progress, start) = progress_line();
        progress.update(&counts(1, 9, 0), start + Duration::from_secs(1));
        progress.update(&counts(4, 6, 0), start + Duration::from_millis(1010));
        progress.finish(None);
        assert_eq!(
            shown(&progress),
            "\r1/10 units (10%), 0 failed\r4/10 units (40%), 0 failed\n"
        );
    }

    #[test]
    fn no_progress_draws_nothing() {
        let (mut progress, _) = progress_line();
        progress.finish(Some(&counts(10, 0, 0)));
        assert_eq!(shown(&progress), "");
    }

    #[test]
    fn allocated_mode_reports_what_it_saved() {
        let c = map::Counts {
            captured: 1000,
            skipped: 3000,
            ..Default::default()
        };
        assert_eq!(
            savings(&c, 512, Some(600 * 1024)),
            "allocated mode: 3000 of 4000 units were free clusters, not read (1.5 MB, 75% of \
             2.0 MB); the image takes 600.0 KB on disk"
        );
        assert_eq!(
            savings(&map::Counts::default(), 512, None),
            "allocated mode: 0 of 0 units were free clusters, not read (0.0 KB, 0% of 0.0 KB)"
        );
    }

    #[test]
    fn floppy_formats_by_name() {
        for (names, geometry) in [
            (["360", "360k", "360K"], (40, 2, 9)),
            (["720", "720k", "720KB"], (80, 2, 9)),
            (["1200", "1.2m", "1.2M"], (80, 2, 15)),
            (["1440", "1.44m", "1.44MiB"], (80, 2, 18)),
        ] {
            for name in names {
                assert_eq!(chs(parse_format(name).unwrap()), geometry, "{name}");
            }
        }
        assert!(parse_format("2.88m").is_err());
    }

    #[test]
    fn geometries_as_c_h_s() {
        assert_eq!(chs(parse_geometry("80/2/18").unwrap()), (80, 2, 18));
        assert!(parse_geometry("80/2").is_err());
        assert!(parse_geometry("80/2/x").is_err());
        assert!(parse_geometry("80/256/9").is_err());
    }

    #[test]
    fn format_and_geometry_conflict() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["sprocket", "image", "--device", "0", "--output", "a.img"]
                    .iter()
                    .chain(args),
            )
        };
        assert!(parse(&["--format", "720"]).is_ok());
        assert!(parse(&["--format", "720", "--geometry", "80/2/9"]).is_err());
        assert!(parse(&["--format", "880"]).is_err());
    }
}
