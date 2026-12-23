use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use libpulse::volume::ChannelVolumes;

use crate::constants::{MAX_NATURAL_VOL, MAX_SCALE_VOL, MAX_VOL_SCALE};

/// Type of PulseAudio stream.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum StreamType {
    #[default]
    Sink,
    SinkInput,
}

/// Meter data for a single stream (sink or sink input).
#[derive(Debug, Clone, Default)]
pub struct MeterData {
    pub t: StreamType,
    pub index: u32,

    pub name: String,
    pub icon: String,
    pub description: String,

    pub volume: ChannelVolumes,
    pub muted: bool,
}

/// Transferrable information pertaining to a stream.
#[derive(Debug)]
pub struct TxStreamData {
    pub data: MeterData,
    pub monitor_index: u32,
}

/// Stored representation of a pulse stream.
pub struct StreamData {
    pub data: MeterData,
    pub peak: u32,
    /// Loudness since the last poll, written by the audio thread's read
    /// callback. A cell rather than a channel message: peaks arrive at 144 Hz
    /// per stream and only the newest one is ever drawn, so queueing them costs
    /// memory a stalled main loop would keep piling up.
    pub peak_cell: Arc<AtomicU32>,
    /// `glib::monotonic_time()` (microseconds) of the last poll.
    pub peak_time: u64,
}

/// Full scale falls to zero in this long, in seconds.
const PEAK_DECAY_SECONDS: f64 = 1.0;

impl StreamData {
    /// Take the newest peak and let an ageing one fall away.
    pub fn poll_peak(&mut self, now: u64) -> bool {
        let fresh = self.peak_cell.swap(0, Ordering::Relaxed);
        let elapsed = now.saturating_sub(self.peak_time) as f64 / 1_000_000.0;
        self.peak_time = now;

        let decay = elapsed * MAX_SCALE_VOL as f64 / PEAK_DECAY_SECONDS;
        let fell = (self.peak as f64 - decay).max(0.0) as u32;
        let peak = fresh.max(fell);

        let changed = peak != self.peak;
        self.peak = peak;
        changed
    }
}

/// Messages from the audio thread to the GTK thread.
pub enum TxMessage {
    DefaultSinkName(String),
    StreamUpdate(StreamType, Box<TxStreamData>),
    StreamRemove(StreamType, u32),
    /// The audio thread could not reach the server; carries the reason.
    ConnectFailed(String),
}

/// Messages from the GTK thread to the audio thread.
///
/// These are the only way to reach a PulseAudio object, which keeps every
/// libpulse call on the single thread that owns them.
pub enum Command {
    SetVolume {
        t: StreamType,
        index: u32,
        volumes: ChannelVolumes,
    },
    SetMuted {
        t: StreamType,
        index: u32,
        mute: bool,
    },
    OpenMonitor {
        t: StreamType,
        index: u32,
        /// Monitor source of a sink, or the sink a sink input plays into.
        monitor_index: u32,
        /// Where the read callback leaves peaks for this stream.
        peak: Arc<AtomicU32>,
    },
    CloseMonitor {
        t: StreamType,
        index: u32,
    },
    /// A parked monitor stream changed state and can be released now. Sent by
    /// the parked stream's own state callback.
    ReleaseParked,
    /// A monitor stream changed state; reapply the current VU state for this
    /// stream on the owner thread. Sent by monitor stream state callbacks.
    ApplyVu {
        t: StreamType,
        index: u32,
    },
    /// The dirty set has work. Sent on the empty-to-non-empty transition only,
    /// so a burst of server events costs one of these rather than one per event.
    Drain,
    SetVu(bool),
    Quit,
}

/// One stream the server reported, and what it did to it.
pub type DirtyEntry = ((StreamType, u32), Kind);

/// What the server told us about a stream since the audio thread last looked.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Re-read it.
    Changed,
    /// It is gone.
    Gone,
    /// It appeared. The one event that outranks a `Gone` for the same index:
    /// indices come back, and a stream the server just created is real.
    Fresh,
}

/// Indices the server reported gone and has not since reported created.
///
/// An introspection request can be answered after the removal was already seen,
/// and the row that reply rebuilds asks for a monitor on a stream that is not
/// there. Creating that monitor and releasing it a moment later is what stranded
/// a node on the server for the life of the connection, so an open for a removed
/// index is refused until a `New` for it says otherwise.
#[derive(Default)]
pub struct Tombstones {
    gone: HashSet<(StreamType, u32)>,
}

/// Tombstones only ever need to cover a server round trip. The cap keeps a
/// forgotten `New` from growing the set for the life of the session; clearing
/// it falls back to the old behaviour rather than losing a meter.
const MAX_TOMBSTONES: usize = 4096;

impl Tombstones {
    pub fn removed(&mut self, key: (StreamType, u32)) {
        if self.gone.len() >= MAX_TOMBSTONES {
            tracing::debug!(limit = MAX_TOMBSTONES, "forgetting the removal record");
            self.gone.clear();
        }
        self.gone.insert(key);
    }

    pub fn created(&mut self, key: (StreamType, u32)) {
        self.gone.remove(&key);
    }

    pub fn refuses(&self, key: (StreamType, u32)) -> bool {
        self.gone.contains(&key)
    }
}

/// Server changes waiting to be looked at.
///
/// The subscription callback runs on PulseAudio's thread once per event, so the
/// obvious shape -- a command per event -- puts an unbounded queue in front of a
/// server that can change its mind a thousand times a second, and costs one
/// introspection round trip per event. Keeping the work as a set bounds what can
/// wait by the number of streams on the server, and collapses a burst into one
/// re-read per stream.
pub struct Dirty {
    entries: Mutex<HashMap<(StreamType, u32), Kind>>,
    server: AtomicBool,
}

impl Dirty {
    pub fn new() -> Self {
        Dirty {
            entries: Mutex::new(HashMap::new()),
            server: AtomicBool::new(false),
        }
    }

    /// Records one stream. Returns true when the audio thread is not already
    /// about to look, which is the case for the first event after a drain.
    pub fn mark(&self, t: StreamType, index: u32, kind: Kind) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let was_empty = entries.is_empty();
        // Once a stream is known gone it stays gone in this batch. A change that
        // the server sent before it noticed the removal must not turn the entry
        // back into a re-read: the re-read finds nothing and the row outlives
        // the stream. Only the creation event outranks a removal.
        let gone = matches!(entries.get(&(t, index)), Some(Kind::Gone));
        if !gone || kind == Kind::Fresh {
            entries.insert((t, index), kind);
        }
        was_empty
    }

    /// Records a server change. Same rule as [`Dirty::mark`].
    pub fn mark_server(&self) -> bool {
        !self.server.swap(true, Ordering::Relaxed)
    }

    /// Takes everything pending, leaving the set empty for the next event.
    pub fn take(&self) -> (Vec<DirtyEntry>, bool) {
        let entries =
            std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner));
        (
            entries.into_iter().collect(),
            self.server.swap(false, Ordering::Relaxed),
        )
    }
}

// --- Peak helpers ---

/// Helper function to scale a raw peak value (0..1) to the volume scale (0..MAX_SCALE_VOL).
///
/// `PA_STREAM_PEAK_DETECT` writes the peak amplitude directly to the buffer as a float in [0, 1].
/// We scale it to match the volume scale used by the VU meter.
pub fn calculate_peak(raw_peak: f32) -> u32 {
    (raw_peak * MAX_NATURAL_VOL as f32 * MAX_VOL_SCALE as f32).round() as u32
}

// --- Metadata helpers ---

/// Resolve the icon name for a sink input, following the same fallback chain as the Python
/// implementation (`slider_win._icon_name_from_sink_input`).
///
/// Fallback order:
/// 1. `application.icon_name` property
/// 2. `media.icon_name` property
/// 3. `application.process.binary` property (e.g., "firefox")
/// 4. `application.name` lowercased with spaces replaced by dashes
/// 5. If no icon name found at all → `"multimedia-volume-control"`
pub fn get_icon_name_from_sink_input(proplist: &libpulse::proplist::Proplist) -> String {
    proplist
        .get_str("application.icon_name")
        .or_else(|| proplist.get_str("media.icon_name"))
        .or_else(|| proplist.get_str("application.process.binary"))
        .or_else(|| {
            proplist
                .get_str("application.name")
                .map(|name| name.to_lowercase().replace(' ', "-"))
        })
        .map(|s| s.to_owned())
        .unwrap_or_else(|| "multimedia-volume-control".to_owned())
}

/// Build the description tooltip for a sink input, following the same format as the Python
/// implementation (`slider_win._name_from_sink_input`).
///
/// Format: `<b>Application Name</b>: Media Name` (e.g., `<b>mpv</b>: Song Title - Artist`)
/// Falls back to just `application.name`, then to `sink_input.name`.
pub fn get_description_from_sink_input(
    item: &libpulse::context::introspect::SinkInputInfo<'_>,
) -> String {
    let app_name = item.proplist.get_str("application.name");
    let media_name = item.proplist.get_str("media.name");

    match (app_name, media_name) {
        (Some(app), Some(media)) => format!("<b>{}</b>: {}", app, media),
        (Some(app), None) => app.to_owned(),
        (None, _) => item.name.clone().unwrap_or_default().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> StreamData {
        StreamData {
            data: MeterData::default(),
            peak: 0,
            peak_cell: Arc::new(AtomicU32::new(0)),
            peak_time: 0,
        }
    }

    #[test]
    fn a_poll_takes_the_loudest_callback_since_the_last_one() {
        let mut s = stream();
        for value in [400, 900, 10] {
            s.peak_cell.fetch_max(value, Ordering::Relaxed);
        }

        assert!(s.poll_peak(0));
        assert_eq!(s.peak, 900);
        assert_eq!(s.peak_cell.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_peak_nobody_reads_does_not_survive_the_next_frame() {
        let mut s = stream();
        s.peak_cell.store(MAX_SCALE_VOL, Ordering::Relaxed);
        assert!(s.poll_peak(0));

        assert!(s.poll_peak(500_000));
        assert_eq!(s.peak, MAX_SCALE_VOL / 2);

        assert!(s.poll_peak(1_500_000));
        assert_eq!(s.peak, 0);

        // Nothing moves, so nothing asks for a redraw.
        assert!(!s.poll_peak(2_500_000));
    }

    #[test]
    fn a_burst_of_events_costs_one_wakeup() {
        let dirty = Dirty::new();
        assert!(dirty.mark(StreamType::Sink, 1, Kind::Changed));
        for _ in 0..64 {
            assert!(!dirty.mark(StreamType::Sink, 1, Kind::Changed));
            assert!(!dirty.mark(StreamType::SinkInput, 2, Kind::Gone));
        }

        let (entries, server) = dirty.take();
        assert_eq!(entries.len(), 2);
        assert!(!server);
        assert!(entries.contains(&((StreamType::Sink, 1), Kind::Changed)));
        assert!(entries.contains(&((StreamType::SinkInput, 2), Kind::Gone)));

        // Empty again, so the next event has to ask for attention itself.
        assert!(dirty.mark(StreamType::Sink, 3, Kind::Changed));
    }

    #[test]
    fn the_last_event_for_a_stream_wins() {
        let dirty = Dirty::new();
        dirty.mark(StreamType::Sink, 1, Kind::Changed);
        dirty.mark(StreamType::Sink, 1, Kind::Gone);
        assert_eq!(dirty.take().0, vec![((StreamType::Sink, 1), Kind::Gone)]);
    }

    #[test]
    fn a_removal_survives_a_change_that_was_already_on_its_way() {
        let dirty = Dirty::new();
        assert!(dirty.mark(StreamType::SinkInput, 1, Kind::Gone));
        assert!(!dirty.mark(StreamType::SinkInput, 1, Kind::Changed));
        assert_eq!(
            dirty.take().0,
            vec![((StreamType::SinkInput, 1), Kind::Gone)]
        );
    }

    #[test]
    fn a_removal_is_refused_until_the_server_creates_it_again() {
        let mut gone = Tombstones::default();
        let key = (StreamType::SinkInput, 42);
        assert!(!gone.refuses(key));

        gone.removed(key);
        assert!(gone.refuses(key));

        // A reply for it does not clear the record -- that reply is what we are
        // guarding against. Only the server saying it created one does.
        gone.removed(key);
        assert!(gone.refuses(key));
        gone.created(key);
        assert!(!gone.refuses(key));
    }

    #[test]
    fn a_creation_outranks_a_removal_in_the_same_batch() {
        let dirty = Dirty::new();
        assert!(dirty.mark(StreamType::SinkInput, 7, Kind::Gone));
        assert!(!dirty.mark(StreamType::SinkInput, 7, Kind::Fresh));
        assert_eq!(
            dirty.take().0,
            vec![((StreamType::SinkInput, 7), Kind::Fresh)]
        );
    }

    #[test]
    fn server_changes_wake_once_too() {
        let dirty = Dirty::new();
        assert!(dirty.mark_server());
        assert!(!dirty.mark_server());
        assert!(dirty.take().1);
        assert!(!dirty.take().1);
    }
}
