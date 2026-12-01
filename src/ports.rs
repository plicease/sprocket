// SPDX-License-Identifier: MIT
//! Connection settings to choose from interactively: the serial ports
//! this machine has, named as DOS would name them where that means
//! something, and the usual baud rates.

use std::fmt;

/// Baud rates offered, slowest first.
pub const BAUDS: [u32; 9] = [300, 1200, 2400, 4800, 9600, 19200, 38400, 57600, 115_200];

/// A serial port to choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    /// What `--port` takes: a device, or `tcp://HOST:PORT`.
    pub name: String,
}

impl Port {
    /// The DOS name of the same port, where there is a conventional one:
    /// the first four PC serial ports are `COM1` to `COM4`.
    pub fn dos_name(&self) -> Option<String> {
        let n: u8 = self.name.strip_prefix("/dev/ttyS")?.parse().ok()?;
        (n < 4).then(|| format!("COM{}", n + 1))
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.dos_name() {
            Some(dos) => write!(f, "{} ({dos})", self.name),
            None if self.name.starts_with("tcp://") => {
                write!(f, "{} (emulator link)", self.name)
            }
            None => f.write_str(&self.name),
        }
    }
}

/// Ports to choose from: `found` (as the system lists them) and `current`
/// (the port the options name), in a natural order (`ttyS2` before
/// `ttyS10`), and the index of `current`.
pub fn ports(found: Vec<String>, current: &str) -> (Vec<Port>, usize) {
    let mut names = found;
    if !names.iter().any(|n| n == current) {
        names.push(current.to_string());
    }
    names.sort_by_key(|n| natural(n));
    names.dedup();
    let at = names.iter().position(|n| n == current).unwrap_or(0);
    (names.into_iter().map(|name| Port { name }).collect(), at)
}

/// The ports the system reports; none if it cannot list them.
pub fn system_ports() -> Vec<String> {
    // Listing may panic on a system without /sys/class/tty.
    std::panic::catch_unwind(serialport::available_ports)
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.port_name)
        .collect()
}

/// Baud rates to choose from, with `current` among them, and its index.
pub fn bauds(current: u32) -> (Vec<u32>, usize) {
    let mut rates = BAUDS.to_vec();
    if !rates.contains(&current) {
        rates.push(current);
        rates.sort_unstable();
    }
    let at = rates.iter().position(|&b| b == current).unwrap_or(0);
    (rates, at)
}

/// A sort key that orders a trailing number by value.
fn natural(name: &str) -> (String, u64, String) {
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, number) = name.split_at(name.len() - digits);
    (
        stem.to_string(),
        number.parse().unwrap_or(0),
        name.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(ports: &[Port]) -> Vec<String> {
        ports.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn ports_have_dos_names_where_meaningful() {
        let found = [
            "/dev/ttyS10",
            "/dev/ttyUSB0",
            "/dev/ttyS1",
            "/dev/ttyS0",
            "/dev/ttyS2",
        ]
        .map(String::from)
        .to_vec();
        let (ports, at) = ports(found, "/dev/ttyS1");
        assert_eq!(
            names(&ports),
            [
                "/dev/ttyS0 (COM1)",
                "/dev/ttyS1 (COM2)",
                "/dev/ttyS2 (COM3)",
                "/dev/ttyS10",
                "/dev/ttyUSB0",
            ]
        );
        assert_eq!(at, 1);
        // The current port is offered even if the system did not list it.
        let (ports, at) = super::ports(Vec::new(), "tcp://127.0.0.1:7000");
        assert_eq!(names(&ports), ["tcp://127.0.0.1:7000 (emulator link)"]);
        assert_eq!(at, 0);
        assert_eq!(
            Port {
                name: "COM3".into()
            }
            .to_string(),
            "COM3"
        );
    }

    #[test]
    fn bauds_include_the_current_rate() {
        assert_eq!(bauds(9600), (BAUDS.to_vec(), 4));
        let (rates, at) = bauds(14400);
        assert_eq!((rates[at], rates.len()), (14400, 10));
        assert!(rates.windows(2).all(|w| w[0] < w[1]));
    }
}
