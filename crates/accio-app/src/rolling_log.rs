//! Diagnostic logs are a recent window, not an append-only database.
//! Keep the current segment and its predecessor. Open per record so a UI
//! and a standalone indexer never keep appending to a retired file.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;

pub struct RollingLog(pub PathBuf);

impl Write for RollingLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        const SEGMENT: u64 = 8 << 20;
        let open = || OpenOptions::new().create(true).append(true).open(&self.0);
        let mut file = open()?;
        if file.metadata()?.len() >= SEGMENT {
            drop(file);
            std::fs::rename(&self.0, self.0.with_extension("log.1"))?;
            file = open()?;
        }
        file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}
