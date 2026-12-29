pub mod ftp;
pub mod s3;
pub mod ssh_sftp_scp;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};

use crate::connection::{ConnectionProfile, Protocol};

/// Bytes moved per read/write step
const CHUNK: usize = 256 * 1024;

pub const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

type Cancel = std::sync::Arc<std::sync::atomic::AtomicBool>;

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<String>,
}

/// UI -> worker.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "Exec is implemented by every backend but not yet wired to a view"
)]
pub enum Command {
    List {
        path: String,
    },
    Download {
        remote_path: String,
        local_path: PathBuf,
    },
    Upload {
        local_path: PathBuf,
        remote_path: String,
    },
    Mkdir {
        path: String,
    },
    Delete {
        path: String,
        is_dir: bool,
    },
    Rename {
        from: String,
        to: String,
    },
    /// SSH only: run a shell command, return combined output.
    Exec {
        command: String,
    },
    /// SSH only: raw bytes typed into interactive shell
    ShellInput(String),
    ResizePty {
        cols: u32,
        rows: u32,
    },
    TrustHostKey,
    Disconnect,
}

/// Worker -> UI.
#[derive(Debug)]
pub enum Event {
    Connected,
    ConnectFailed(String),
    HostKeyUnknown {
        host: String,
        fingerprint: String,
        key_type: String,
    },
    Listing {
        path: String,
        entries: Vec<RemoteEntry>,
        first: bool,
        complete: bool,
    },
    Progress {
        transferred: u64,
        total: u64,
        label: String,
    },
    TransferCancelled {
        label: String,
    },
    TransferDone {
        label: String,
    },
    ExecOutput(String),
    ShellOutput(String),
    Error(String),
    Disconnected,
}

pub struct WorkerHandle {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tx: Sender<Command>,
    rx: Receiver<Event>,
    _thread: std::thread::JoinHandle<()>,
}

impl WorkerHandle {
    /// Asks the worker to abandon whatever transfer it is running
    pub fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Fire-and-forget send
    pub fn send(&self, cmd: Command) {
        self.tx.send(cmd).ok();
    }

    /// Non-blocking drain of pending events
    pub fn try_recv(&self) -> Result<Event, std::sync::mpsc::TryRecvError> {
        self.rx.try_recv()
    }
}

/// Spawns the worker for a profile's protocol
pub fn spawn(profile: ConnectionProfile) -> WorkerHandle {
    let (tx, cmd_rx) = std::sync::mpsc::channel::<Command>();
    let (evt_tx, rx) = std::sync::mpsc::channel::<Event>();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let thread = match profile.protocol {
        Protocol::Ssh | Protocol::Sftp | Protocol::Scp => {
            let cancel = cancel.clone();
            std::thread::spawn(move || ssh_sftp_scp::run(profile, cmd_rx, evt_tx, cancel))
        }
        Protocol::Ftp => {
            let cancel = cancel.clone();
            std::thread::spawn(move || ftp::run(profile, cmd_rx, evt_tx, cancel))
        }
        Protocol::S3 => {
            let cancel = cancel.clone();
            std::thread::spawn(move || s3::run(profile, cmd_rx, evt_tx, cancel))
        }
    };

    WorkerHandle {
        cancel,
        tx,
        rx,
        _thread: thread,
    }
}

trait Backend: Sized {
    fn connect(
        profile: &ConnectionProfile,
        cmd_rx: &Receiver<Command>,
        evt_tx: &Sender<Event>,
    ) -> anyhow::Result<Self>;

    fn handle(
        &mut self,
        profile: &ConnectionProfile,
        cmd: &Command,
        evt_tx: &Sender<Event>,
        cancel: &Cancel,
    ) -> anyhow::Result<()>;

    fn shutdown(self) {}
}

fn drive<B: Backend>(
    profile: ConnectionProfile,
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<Event>,
    cancel: Cancel,
) {
    let mut backend = match B::connect(&profile, &cmd_rx, &evt_tx) {
        Ok(backend) => backend,
        Err(e) => {
            evt_tx.send(Event::ConnectFailed(format!("{e:#}"))).ok();
            return;
        }
    };
    evt_tx.send(Event::Connected).ok();

    while let Ok(cmd) = cmd_rx.recv() {
        let stop = matches!(cmd, Command::Disconnect);

        cancel.store(false, std::sync::atomic::Ordering::Relaxed);

        if let Err(e) = backend.handle(&profile, &cmd, &evt_tx, &cancel) {
            evt_tx.send(classify(&cmd, e)).ok();
        }
        if stop {
            break;
        }
    }

    backend.shutdown();
    evt_tx.send(Event::Disconnected).ok();
}

struct LocalEntry {
    pub path: std::path::PathBuf,
    pub relative: String,
    pub is_dir: bool,
}

fn walk_local(
    root: &std::path::Path,
    cancel: &Cancel,
    visit: &mut impl FnMut(LocalEntry) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    walk_from(root, String::new(), cancel, visit)
}

fn walk_from(
    dir: &std::path::Path,
    prefix: String,
    cancel: &Cancel,
    visit: &mut impl FnMut(LocalEntry) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        if cancelled(cancel) {
            anyhow::bail!("cancelled");
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let is_dir = entry.file_type()?.is_dir();

        visit(LocalEntry {
            path: entry.path(),
            relative: relative.clone(),
            is_dir,
        })?;

        if is_dir {
            walk_from(&entry.path(), relative, cancel, visit)?;
        }
    }

    Ok(())
}

fn cancelled(flag: &Cancel) -> bool {
    flag.load(std::sync::atomic::Ordering::Relaxed)
}
fn classify(cmd: &Command, error: anyhow::Error) -> Event {
    let message = format!("{error:#}");
    let label = match cmd {
        Command::Download { remote_path, .. } => remote_path.clone(),
        Command::Upload { remote_path, .. } => remote_path.clone(),
        _ => String::new(),
    };

    if message == "cancelled" {
        Event::TransferCancelled { label }
    } else {
        Event::Error(message)
    }
}

fn format_unix_time(secs: i64) -> Option<String> {
    if !(-62_167_219_200..=253_402_300_799).contains(&secs) {
        return None;
    }
    let minutes = secs.rem_euclid(86_400) / 60;
    let days = secs.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = era * 400 + year_of_era + i64::from(month <= 2);

    Some(format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        minutes / 60,
        minutes % 60
    ))
}

#[cfg(test)]
mod tests {
    use super::format_unix_time;

    #[test]
    fn unix_times_format_as_utc() {
        for (secs, expected) in [
            (0, "1970-01-01 00:00"),
            (-1, "1969-12-31 23:59"),
            (951_782_399, "2000-02-28 23:59"),
            (951_782_400, "2000-02-29 00:00"),
            (4_107_542_399, "2100-02-28 23:59"),
            (4_107_542_400, "2100-03-01 00:00"),
            (253_402_300_799, "9999-12-31 23:59"),
        ] {
            assert_eq!(format_unix_time(secs).as_deref(), Some(expected));
        }
    }

    #[test]
    fn out_of_range_times_are_none() {
        assert_eq!(format_unix_time(253_402_300_800), None);
        assert_eq!(format_unix_time(i64::MIN), None);
        assert_eq!(format_unix_time(i64::MAX), None);
    }
}
