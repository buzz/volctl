use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use libpulse::context::Context;
use libpulse::def::BufferAttr;
use libpulse::mainloop::threaded::Mainloop;
use libpulse::sample::{Format, Spec};
use libpulse::stream::{FlagSet as StreamFlagSet, PeekResult, State as StreamState, Stream};

use super::types::{Command, StreamType, calculate_peak};
use crate::constants::PEAKS_RATE;
use crate::errors::PulseError;

/// Create a monitor stream for peak detection on a given sink or sink input.
pub fn create_monitor_stream(
    context: &RefCell<Context>,
    mainloop: &RefCell<Mainloop>,
    t: StreamType,
    stream_index: u32,
    monitor_index: u32,
    peak: &Arc<AtomicU32>,
    vu_enabled: &Arc<AtomicBool>,
) -> Result<Rc<RefCell<Stream>>, PulseError> {
    // A sink is recorded from its monitor source, addressed by index; a sink
    // input is attached to itself with set_monitor_stream below.
    let source = match t {
        StreamType::Sink => Some(monitor_index.to_string()),
        StreamType::SinkInput => None,
    };
    let attr = BufferAttr {
        // The spec below is 144 Hz mono f32, so one 4 byte fragment is exactly
        // one sample and one peak per callback.
        fragsize: 4,
        // ~2 minutes of peaks, instead of growing without bound if reads stall.
        maxlength: 64 * 1024,
        ..Default::default()
    };

    let spec = Spec {
        channels: 1,
        format: Format::F32le,
        rate: PEAKS_RATE,
    };

    if !spec.is_valid() {
        return Err(PulseError::StreamCreation);
    }

    let stream = {
        let mut ml = mainloop.borrow_mut();
        ml.lock();
        let created = Stream::new(&mut context.borrow_mut(), "Peak Detect", &spec, None);
        ml.unlock();
        created
    };
    let Some(stream) = stream else {
        return Err(PulseError::StreamCreation);
    };
    let stream = Rc::new(RefCell::new(stream));

    {
        let mut stream_mut = stream.borrow_mut();
        if t == StreamType::SinkInput && stream_mut.set_monitor_stream(stream_index).is_err() {
            drop(stream_mut);
            teardown_monitor_stream(mainloop, stream);
            return Err(PulseError::StreamCreation);
        }

        // Setup read callback BEFORE connect_record to avoid a race where
        // PulseAudio delivers data before the handler is installed.
        //
        // Weak on purpose: the closure lives inside the Stream, so a strong Rc
        // would form a Stream -> callback -> Stream cycle and leak every C
        // pa_stream with its audio buffers.
        let stream_weak = Rc::downgrade(&stream);
        let peak_cell = Arc::clone(peak);
        let vu_enabled = vu_enabled.clone();

        stream_mut.set_read_callback(Some(Box::new(move |_| {
            // IMPORTANT: We are in the pulse thread.
            // Safe to borrow: callbacks only fire while the mainloop is locked.
            let Some(stream_rc) = stream_weak.upgrade() else {
                return;
            };
            // libpulse calls this from C, so a panic cannot unwind through it:
            // the runtime aborts the process instead. Nothing in the peak path
            // is worth dying for, so stop the unwind here and log.
            if catch_unwind(AssertUnwindSafe(|| {
                monitor_read_callback(&mut stream_rc.borrow_mut(), &peak_cell, &vu_enabled);
            }))
            .is_err()
            {
                tracing::error!(?t, stream_index, "panic in monitor read callback");
            }
        })));

        // Build flags: always use DONT_MOVE, ADJUST_LATENCY, PEAK_DETECT.
        // For sink inputs, add DONT_INHIBIT_AUTO_SUSPEND so PA can auto-suspend
        // the monitor stream when the app is idle (saves CPU).
        //
        // NOTE: No START_CORKED here. A stream created while VU is off reads and
        // discards its data, and Command::SetVu corks it from then on. Starting
        // corked would mean tracking an uncork against the READY transition.
        let flags = StreamFlagSet::DONT_MOVE
            | StreamFlagSet::ADJUST_LATENCY
            | StreamFlagSet::PEAK_DETECT
            | if t == StreamType::SinkInput {
                StreamFlagSet::DONT_INHIBIT_AUTO_SUSPEND
            } else {
                StreamFlagSet::empty()
            };

        let mut ml = mainloop.borrow_mut();
        ml.lock();
        let res = stream_mut.connect_record(source.as_deref(), Some(&attr), flags);
        // End the borrow before releasing the lock: the read callback takes the
        // same RefCell, and it may fire as soon as PulseAudio is unlocked.
        drop(stream_mut);
        ml.unlock();

        if res.is_err() {
            teardown_monitor_stream(mainloop, stream);
            return Err(PulseError::StreamCreation);
        }
    }
    Ok(stream)
}

/// Retire a monitor stream that was never connected: drop the callbacks libpulse
/// may still be invoking, disconnect, and release the last reference.
///
/// All of it under the mainloop lock, and the drop in particular: the binding's
/// `Drop` calls `pa_stream_unref` without taking the lock, so letting the last
/// `Rc` die outside it frees the stream's callback queue while the PulseAudio
/// thread may be pushing onto it. That is the `pa_queue_push` assertion.
pub fn teardown_monitor_stream(mainloop: &RefCell<Mainloop>, stream: Rc<RefCell<Stream>>) {
    let mut ml = mainloop.borrow_mut();
    ml.lock();
    release_locked(stream);
    ml.unlock();
}

/// A stream the daemon has not answered yet cannot be cancelled.
///
/// `pa_stream_disconnect()` answers `PA_ERR_BADSTATE` for it, so the only move
/// left is `unref`, which frees our side while the create request is still on the
/// wire. The daemon then goes ahead and creates the node, and no client object
/// owns it: it outlives the stream it was tapping, the app's own books stay
/// balanced, and only closing the connection clears it.
fn cannot_be_cancelled(state: StreamState) -> bool {
    state == StreamState::Creating
}

/// Releases a monitor stream, or hands it back if it cannot be released yet.
///
/// `Some` means it is still being created: the caller keeps it alive until the
/// state callback installed here asks for another pass. Dropping one in that
/// state is what left a source-output stranded on the server.
pub fn release_monitor_stream(
    mainloop: &RefCell<Mainloop>,
    stream: Rc<RefCell<Stream>>,
    wake: Sender<Command>,
) -> Option<Rc<RefCell<Stream>>> {
    let mut ml = mainloop.borrow_mut();
    ml.lock();

    let parked = {
        let mut stream = stream.borrow_mut();
        stream.set_read_callback(None);
        cannot_be_cancelled(stream.get_state())
    };

    let parked = if parked {
        // Weak again: this closure lives inside the stream it must not keep alive.
        let weak = Rc::downgrade(&stream);
        stream
            .borrow_mut()
            .set_state_callback(Some(Box::new(move || {
                if let Some(stream) = weak.upgrade()
                    && !cannot_be_cancelled(stream.borrow().get_state())
                {
                    let _ = wake.send(Command::ReleaseParked);
                }
            })));
        Some(stream)
    } else {
        release_locked(stream);
        None
    };

    ml.unlock();
    parked
}

/// Clears what libpulse may call, cancels, and drops the last reference. The
/// mainloop lock has to be held by the caller.
fn release_locked(stream: Rc<RefCell<Stream>>) {
    let state;
    {
        let mut stream = stream.borrow_mut();
        stream.set_read_callback(None);
        stream.set_state_callback(None);
        state = stream.get_state();
        if state == StreamState::Ready {
            let _ = stream.disconnect();
        }
    }

    // `strong` has to be 1: anything higher means another owner kept the pa_stream
    // alive past the map entry, so unref never reached the daemon's destroy.
    let strong = Rc::strong_count(&stream);
    drop(stream);
    tracing::debug!(?state, strong, "released monitor stream");
}

/// Standalone callback logic for monitors.
/// Always reads and discards audio data (prevents buffer overflow), but only
/// records a peak while `vu_enabled` is set. The cell takes `fetch_max`, so
/// several callbacks between two polls keep the loudest of them.
fn monitor_read_callback(stream: &mut Stream, peak: &AtomicU32, vu_enabled: &Arc<AtomicBool>) {
    let mut raw_peak: f32 = 0.0;

    while stream.readable_size().unwrap_or(0) > 0 {
        match stream.peek() {
            Ok(PeekResult::Data(bytes)) => {
                // Convert slice to array safely
                if let Ok(buf) = bytes.try_into() {
                    let val = f32::from_le_bytes(buf);
                    raw_peak = val.max(raw_peak);
                }
                let _ = stream.discard();
            }
            Ok(PeekResult::Hole(_)) => {
                let _ = stream.discard();
            }
            Ok(PeekResult::Empty) => break,
            Err(e) => {
                tracing::warn!(error = %e, "peek() failed on monitor stream, stopping read loop");
                break;
            }
        }
    }

    // Only record peaks when VU monitoring is active
    if raw_peak > 0.0 && vu_enabled.load(Ordering::Relaxed) {
        peak.fetch_max(calculate_peak(raw_peak), Ordering::Relaxed);
    }
}

/// Enable or disable VU peak monitoring on all monitor streams.
/// When disabled, streams are corked (stops data flow) but the read
/// callback stays installed. Removing and re-adding the callback breaks
/// PulseAudio's PEAK_DETECT state, causing peaks to stop updating.
pub fn set_vu_enabled<'a>(
    mainloop: &RefCell<Mainloop>,
    streams: impl Iterator<Item = &'a Rc<RefCell<Stream>>>,
    enabled: bool,
) {
    let mut mainloop = mainloop.borrow_mut();
    mainloop.lock();

    for stream_rc in streams {
        let mut monitor = stream_rc.borrow_mut();
        // Only operate on streams that are fully connected (READY).
        // Streams in CREATING state will be handled when they transition.
        if monitor.get_state() == StreamState::Ready {
            // No completion callback: one would hand libpulse a pointer into
            // this stream's wrapper, to be called whenever the operation ends,
            // including after the wrapper is gone. We don't need to know.
            if enabled {
                // Uncork to resume data flow. The read callback is already
                // installed from stream creation and stays active.
                if monitor.is_corked().unwrap_or(false) {
                    let _ = monitor.uncork(None);
                }
            } else {
                // Cork to stop data flow. The callback stays installed
                // so PEAK_DETECT state is preserved.
                if !monitor.is_corked().unwrap_or(true) {
                    let _ = monitor.cork(None);
                }
            }
        }
    }

    mainloop.unlock();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_stream_still_being_created_has_to_be_parked() {
        assert!(cannot_be_cancelled(StreamState::Creating));
        for state in [
            StreamState::Unconnected,
            StreamState::Ready,
            StreamState::Failed,
            StreamState::Terminated,
        ] {
            assert!(!cannot_be_cancelled(state), "{state:?} can be released");
        }
    }
}
