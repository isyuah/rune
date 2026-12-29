//! The MP4 source can queue seconds of compressed samples after ReadSample returns.
//! Stop its chain of BeginRead completions between decoder requests. The file read
//! itself is complete: no borrowed buffer or blocked MF worker survives BeginRead.

use super::{ByteStreamCom, Source, mf};
use crate::win_com::mf::{IMFAsyncResult, IMFByteStream};
use rune_win32::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};
use std::collections::VecDeque;
use std::fs::File;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

// Allow one large keyframe up front. Subsequent samples earn the clip's mean
// packet size. Keep sub-block debt across pulls: MP4 reads 256 KiB at a time
// even when one block contains several frames.
const BURST_BYTES: i64 = 3 * 1024 * 1024;
// VBR frames and decoder priming may consume more than the estimate. Only
// extend the budget while the decoder is still waiting for its sample.
const REFILL: Duration = Duration::from_millis(1);

struct Completion {
    result: IMFAsyncResult,
    bytes: u32,
}

// SAFETY: the owned MFCreateAsyncResult is designed for cross-thread callback
// dispatch. Its state and callback stay opaque and are only used by MF.
unsafe impl Send for Completion {}

#[derive(Default)]
enum Mode {
    #[default]
    Open,
    Reading,
    Idle,
    Closing,
}

#[derive(Default)]
struct State {
    mode: Mode,
    credit: i64,
    pending: VecDeque<Completion>,
}

#[derive(Default)]
pub(super) struct Dispatch {
    state: Mutex<State>,
    changed: Condvar,
}

impl Dispatch {
    pub(super) fn complete(&self, result: IMFAsyncResult, bytes: u32) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if matches!(state.mode, Mode::Closing) {
            drop(state);
            return mf::library()?.invoke(&result);
        }
        state.pending.push_back(Completion { result, bytes });
        self.changed.notify_one();
        Ok(())
    }

    fn next(&self) -> Option<IMFAsyncResult> {
        let mut state = self.state.lock().unwrap();
        loop {
            if matches!(state.mode, Mode::Closing) {
                return state.pending.pop_front().map(|read| read.result);
            }
            if state.pending.is_empty() || matches!(state.mode, Mode::Idle) {
                state = self.changed.wait(state).unwrap();
                continue;
            }
            if matches!(state.mode, Mode::Reading) && state.credit <= 0 {
                let (next, timeout) = self.changed.wait_timeout(state, REFILL).unwrap();
                state = next;
                if timeout.timed_out() && matches!(state.mode, Mode::Reading) && state.credit <= 0 {
                    state.credit = 512 * 1024;
                }
                continue;
            }
            let read = state.pending.pop_front().unwrap();
            if matches!(state.mode, Mode::Reading) {
                state.credit -= i64::from(read.bytes);
            }
            return Some(read.result);
        }
    }
}

/// Owned exclusively by the reader. Its worker posts completions outside the
/// source's BeginRead call and outside the lock, so MF may safely reenter.
pub(in super::super) struct ReadDemand {
    dispatch: Arc<Dispatch>,
    worker: Option<JoinHandle<()>>,
    len: u64,
    frame_bytes: i64,
}

impl ReadDemand {
    fn start(len: u64) -> std::io::Result<Self> {
        let dispatch = Arc::new(Dispatch::default());
        let queue = dispatch.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("rune-mp4-input".into())
            .spawn(move || {
                let _com = match super::super::still::ComGuard::init_mta() {
                    Ok(guard) => guard,
                    Err(error) => {
                        tx.send(Err(error)).ok();
                        return;
                    }
                };
                tx.send(Ok(())).ok();
                let lib = mf::library().expect("Media Foundation loaded before source resolution");
                while let Some(result) = queue.next() {
                    if let Err(error) = lib.invoke(&result) {
                        eprintln!("rune: MP4 read callback: {error}");
                    }
                }
            })?;
        rx.recv()
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)?;
        Ok(Self {
            dispatch,
            worker: Some(worker),
            len,
            frame_bytes: 0,
        })
    }

    pub(in super::super) fn configure(&mut self, duration: f64, frame: Option<f64>) {
        self.frame_bytes = match frame {
            Some(frame) if duration > 0.0 => {
                ((self.len as f64 * frame / duration) as i64).min(BURST_BYTES)
            }
            _ => 256 * 1024,
        };
    }

    fn set(&self, mode: Mode) {
        self.dispatch.state.lock().unwrap().mode = mode;
        self.dispatch.changed.notify_one();
    }

    pub(in super::super) fn read(&self) {
        let mut state = self.dispatch.state.lock().unwrap();
        state.credit = if matches!(state.mode, Mode::Open) {
            BURST_BYTES
        } else {
            (state.credit + self.frame_bytes).min(BURST_BYTES)
        };
        state.mode = Mode::Reading;
        self.dispatch.changed.notify_one();
    }

    pub(in super::super) fn idle(&self) {
        self.set(Mode::Idle);
    }

    pub(in super::super) fn resume(&self) {
        self.set(Mode::Open);
    }
}

impl Drop for ReadDemand {
    fn drop(&mut self) {
        self.set(Mode::Closing);
        self.worker.take().unwrap().join().ok();
    }
}

/// Use the validated local path and pin a read-only handle for the whole session.
/// Reparse points keep the native MF file handler's existing resolution semantics.
pub(in super::super) fn open(path: &Path) -> std::io::Result<Option<(IMFByteStream, ReadDemand)>> {
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(None);
    }
    let demand = ReadDemand::start(metadata.len())?;
    let stream = ByteStreamCom::from_source(Source::Wallpaper {
        file,
        len: metadata.len(),
        dispatch: demand.dispatch.clone(),
    });
    Ok(Some((stream, demand)))
}
