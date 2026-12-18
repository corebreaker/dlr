//! The `.part` file that receives a download, renamed to its final name once complete.
//!
//! The file stays locked while open, so that two downloads, in one run or in two, never write the
//! same file. It is opened without truncating, and only emptied once locked: a download that
//! loses the race leaves the data of the other one alone.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::resume::{control_path, part_path};
use crate::checksum::Hasher;

pub struct PartFile {
    /// The final name.
    path: PathBuf,
    part: PathBuf,
    control: PathBuf,
    file: File,
}

impl PartFile {
    /// Opens `<path>.part` for a download from scratch: created if needed, emptied once locked.
    pub fn create(path: &Path) -> Result<Self> {
        let part = part_path(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part)
            .with_context(|| format!("cannot create {}", part.display()))?;
        let opened = Self::locked(path, part, file)?;
        opened
            .file
            .set_len(0)
            .with_context(|| format!("cannot truncate {}", opened.part.display()))?;
        Ok(opened)
    }

    /// Opens the `<path>.part` file an earlier run left, to resume it.
    pub fn open(path: &Path) -> Result<Self> {
        let part = part_path(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .with_context(|| format!("cannot open {}", part.display()))?;
        Self::locked(path, part, file)
    }

    fn locked(path: &Path, part: PathBuf, file: File) -> Result<Self> {
        // Other failures mean that locks are not supported, as on some network drives: do
        // without.
        if let Err(TryLockError::WouldBlock) = file.try_lock() {
            bail!("{} is being written by another download", part.display());
        }
        Ok(Self {
            path: path.to_owned(),
            control: control_path(path),
            part,
            file,
        })
    }

    /// The final name.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `<path>.part`.
    pub fn part(&self) -> &Path {
        &self.part
    }

    /// `<path>.dlr`: the control file.
    pub fn control(&self) -> &Path {
        &self.control
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// Writes `data` at `offset`, whatever the position of the file.
    pub fn write_at(&self, data: &[u8], offset: u64) -> Result<()> {
        write_all_at(&self.file, data, offset)
            .with_context(|| format!("cannot write {}", self.part.display()))
    }

    /// Renames `<path>.part` to its final name, then removes the control file. The lock is held
    /// until the rename, so that no other download takes the file over in between.
    pub fn complete(self) -> Result<()> {
        fs::rename(&self.part, &self.path).with_context(|| {
            format!(
                "cannot rename {} to {}",
                self.part.display(),
                self.path.display()
            )
        })?;
        drop(self.file);
        remove_if_exists(&self.control)
    }

    /// Closes the file and keeps it for a later run; returns `<path>.part`.
    pub fn keep(self) -> PathBuf {
        self.part
    }

    /// Closes the file, then removes it with its control file.
    pub fn discard(self) -> Result<()> {
        drop(self.file);
        remove_if_exists(&self.part)?;
        remove_if_exists(&self.control)
    }

    /// Removes the files while they are still open: for Ctrl+C, which cannot wait for the
    /// download to close them.
    pub fn remove_now(&self) {
        let _ = fs::remove_file(&self.part);
        let _ = fs::remove_file(&self.control);
    }
}

/// Hash of the first `length` bytes of `file`, read from its start.
pub fn hash_prefix(mut file: &File, length: u64) -> io::Result<Hasher> {
    let mut hasher = Hasher::default();
    let mut buffer = vec![0; 256 * 1024];
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = file.take(length);
    loop {
        let read = prefix.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher);
        }
        hasher.update(&buffer[..read]);
    }
}

pub fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    // `seek_write` may write less than asked.
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                data = &data[written..];
                offset += written as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_part_file_cannot_be_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.iso");
        let first = PartFile::create(&path).unwrap();
        first.write_at(b"world", 6).unwrap();
        first.write_at(b"hello ", 0).unwrap();

        let error = PartFile::create(&path).err().expect("the file is locked");
        assert!(
            error
                .to_string()
                .ends_with("a.iso.part is being written by another download"),
            "{error}"
        );
        assert!(PartFile::open(&path).is_err());

        let digest = hash_prefix(first.file(), 5).unwrap().digest();
        let mut expected = Hasher::default();
        expected.update(b"hello");
        assert_eq!(digest, expected.digest());

        first.complete().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello world");
        assert!(!part_path(&path).exists());
    }
}
