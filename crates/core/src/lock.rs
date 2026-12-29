//! Locks shared by the recorder and the `picket` command. Each lasts as long as its file.

use std::fs::{File, TryLockError};

use crate::{Result, config};

const DOWNLOADING: &str = "downloading.lock";

fn open(name: &str) -> Result<File> {
    Ok(File::create(config::data_dir()?.join(name))?)
}

/// Takes an exclusive lock, or returns `None` if it is held.
pub fn try_exclusive(name: &str) -> Result<Option<File>> {
    let file = open(name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Marks a speed test as downloading until the returned file is dropped.
pub fn start_download() -> Result<File> {
    let file = open(DOWNLOADING)?;
    // Waits only for `is_downloading`, which lets go at once.
    file.lock()?;
    Ok(file)
}

/// Whether any speed test is downloading right now.
pub fn is_downloading() -> Result<bool> {
    match open(DOWNLOADING)?.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}
