//! Single instance over a local socket (a named pipe on Windows, an abstract
//! socket on Linux). The first process listens; a later one connects, sends
//! its CLI command as one line, and exits.

use interprocess::local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Stream};
use log::{debug, warn};
use std::io::{self, BufRead, BufReader, Write};
use std::sync::mpsc;

/// What a second launch asks the running instance to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCommand {
    /// `--toggle-transcription`.
    Toggle,
    /// `--cancel`.
    Cancel,
    /// A plain launch: bring up the settings window.
    ShowSettings,
}

impl CliCommand {
    fn as_str(self) -> &'static str {
        match self {
            CliCommand::Toggle => "toggle",
            CliCommand::Cancel => "cancel",
            CliCommand::ShowSettings => "show-settings",
        }
    }

    fn parse(s: &str) -> Option<CliCommand> {
        match s.trim() {
            "toggle" => Some(CliCommand::Toggle),
            "cancel" => Some(CliCommand::Cancel),
            "show-settings" => Some(CliCommand::ShowSettings),
            _ => None,
        }
    }
}

pub enum Instance {
    /// This process owns the name; commands from later launches arrive here.
    Primary(mpsc::Receiver<CliCommand>),
    /// Another process owns the name.
    Secondary(Secondary),
}

/// A connection to the running instance.
pub struct Secondary {
    stream: Stream,
}

impl Secondary {
    pub fn send(mut self, command: CliCommand) -> io::Result<()> {
        self.stream
            .write_all(format!("{}\n", command.as_str()).as_bytes())?;
        self.stream.flush()
    }
}

/// Claims `name`, or connects to the process that already has it.
///
/// On Windows the first pipe instance is created with
/// `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a second `create` fails while the
/// first process lives; on Linux the abstract name is likewise exclusive.
pub fn acquire(name: &str) -> io::Result<Instance> {
    let ns_name = name.to_ns_name::<GenericNamespaced>()?;
    let listener = match ListenerOptions::new().name(ns_name.clone()).create_sync() {
        Ok(listener) => listener,
        Err(create_err) => {
            debug!("Local socket {name:?} is taken ({create_err}); connecting");
            return match Stream::connect(ns_name) {
                Ok(stream) => Ok(Instance::Secondary(Secondary { stream })),
                // Neither ours nor answering (e.g. the owner is exiting).
                Err(_) => Err(create_err),
            };
        }
    };

    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("single-instance".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let conn = match conn {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("Single-instance connection failed: {e}");
                        continue;
                    }
                };
                let mut line = String::new();
                if let Err(e) = BufReader::new(conn).read_line(&mut line) {
                    warn!("Reading a single-instance command failed: {e}");
                    continue;
                }
                match CliCommand::parse(&line) {
                    Some(cmd) => {
                        if tx.send(cmd).is_err() {
                            break;
                        }
                    }
                    None => warn!("Unknown single-instance command {line:?}"),
                }
            }
        })?;
    Ok(Instance::Primary(rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn second_instance_forwards_its_command() {
        let name = format!("com.ajroas.medict.test-{}", std::process::id());
        let Instance::Primary(rx) = acquire(&name).unwrap() else {
            panic!("first acquire must be primary");
        };
        for cmd in [
            CliCommand::Toggle,
            CliCommand::Cancel,
            CliCommand::ShowSettings,
        ] {
            let Instance::Secondary(secondary) = acquire(&name).unwrap() else {
                panic!("second acquire must be secondary");
            };
            secondary.send(cmd).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), cmd);
        }
    }

    #[test]
    fn commands_round_trip_as_text() {
        for cmd in [
            CliCommand::Toggle,
            CliCommand::Cancel,
            CliCommand::ShowSettings,
        ] {
            assert_eq!(CliCommand::parse(cmd.as_str()), Some(cmd));
        }
        assert_eq!(CliCommand::parse("bogus"), None);
    }
}
