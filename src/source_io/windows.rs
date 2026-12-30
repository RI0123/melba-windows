//! The reader shared by tags and decoder probing. Queue entries are ordinary
//! files, whose reads return promptly, so checking for cancellation around
//! each one is enough.
use melba_cdm::operation::{self, Operation};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;
use symphonia::core::io::MediaSource;

pub(crate) struct SourceFile {
    file: File,
    operation: Option<Operation>,
}

impl SourceFile {
    pub(crate) fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let operation = operation::current();
        operation::check()?;
        let file = File::open(path)?;
        // A pipe or device name would block with nothing able to wake it.
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(Self { file, operation })
    }

    fn check(&self) -> io::Result<()> {
        operation::check()?;
        if let Some(operation) = &self.operation {
            operation.check()?;
        }
        Ok(())
    }
}

impl Read for SourceFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.file.read(buffer)
    }
}

impl Seek for SourceFile {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.file.seek(to)
    }
}

impl MediaSource for SourceFile {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        self.file.metadata().ok().map(|m| m.len())
    }
}
