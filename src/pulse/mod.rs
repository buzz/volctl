use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use libpulse::volume::{ChannelVolumes, Volume};

use crate::constants::MAX_NATURAL_VOL;
use crate::errors::PulseError;

mod monitor;
mod owner;
pub mod types;

use types::Command;
use types::{Dirty, TxMessage};
pub use types::{MeterData, StreamData, StreamType, TxStreamData};

/// The PulseAudio controller, as the GTK thread sees it.
///
/// It holds no PulseAudio object. The context, the mainloop and every monitor
/// stream belong to the thread created by [`Pulse::start`], which drives them
/// from the [`Command`]s sent here and reports back through [`TxMessage`]s.
/// What stays on this side is a cache of what the server last told us, which is
/// all the UI ever reads.
pub struct Pulse {
    cmd_tx: Sender<Command>,
    msg_rx: Receiver<TxMessage>,
    /// The halves `start()` hands to the audio thread; `None` once started.
    thread_halves: Option<(Receiver<Command>, Sender<TxMessage>)>,

    /// When false, peak monitor callbacks do not record peaks. Monitor streams
    /// are corked when disabled; the read callback stays installed so
    /// PEAK_DETECT state is preserved across transitions.
    vu_enabled: Arc<AtomicBool>,

    /// Where the PulseAudio thread parks server changes for the audio thread.
    dirty: Arc<Dirty>,

    /// Connection failure reported by the audio thread, told to the user once.
    error: Option<PulseError>,

    pub default_sink: u32,
    pub active_sink: u32,

    default_sink_name: Option<String>,

    sinks: HashMap<u32, StreamData>,
    sink_inputs: HashMap<u32, StreamData>,
}

impl Pulse {
    /// Creates a controller. Nothing connects until [`Pulse::start`].
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let (msg_tx, msg_rx) = channel();

        Pulse {
            cmd_tx,
            msg_rx,
            thread_halves: Some((cmd_rx, msg_tx)),
            vu_enabled: Arc::new(AtomicBool::new(false)),
            dirty: Arc::new(Dirty::new()),
            error: None,
            default_sink: u32::MAX,
            active_sink: u32::MAX,
            default_sink_name: None,
            sinks: HashMap::new(),
            sink_inputs: HashMap::new(),
        }
    }

    /// Spawns the audio thread. Only the first call does anything, so a second
    /// activation cannot leave two threads owning two contexts.
    pub fn start(&mut self) {
        let Some((cmd_rx, msg_tx)) = self.thread_halves.take() else {
            return;
        };
        let echo = self.cmd_tx.clone();
        let vu_enabled = Arc::clone(&self.vu_enabled);
        let dirty = Arc::clone(&self.dirty);

        if let Err(e) = std::thread::Builder::new()
            .name("pulse-audio".to_owned())
            .spawn(move || owner::run(cmd_rx, echo, msg_tx, vu_enabled, dirty))
        {
            tracing::error!(error = %e, "Could not start the PulseAudio thread");
            self.error = Some(PulseError::ConnectionFailed(e.to_string()));
        }
    }

    /// Takes a connection failure to show it once.
    pub fn take_error(&mut self) -> Option<PulseError> {
        self.error.take()
    }

    fn send(&self, command: Command) {
        if self.cmd_tx.send(command).is_err() {
            tracing::error!("PulseAudio thread is gone, ignoring the request");
        }
    }

    /// Sets the volume of the stream.
    pub fn set_volume(&self, t: StreamType, index: u32, volumes: ChannelVolumes) {
        self.send(Command::SetVolume { t, index, volumes });
    }

    /// Mutes or unmutes a stream.
    pub fn set_muted(&self, t: StreamType, index: u32, mute: bool) {
        // Unmuting a stream whose volume is at zero would leave it silent, so
        // restore it to 100% first.
        if !mute {
            let entry = match t {
                StreamType::Sink => self.sinks.get(&index),
                StreamType::SinkInput => self.sink_inputs.get(&index),
            };

            if let Some(entry) = entry
                && entry.data.volume.max().0 == Volume::MUTED.0
            {
                let mut volumes = ChannelVolumes::default();
                volumes.set_len(entry.data.volume.len());
                volumes.set(entry.data.volume.len(), Volume(MAX_NATURAL_VOL));
                self.set_volume(t, index, volumes);
            }
        }

        self.send(Command::SetMuted { t, index, mute });
    }

    /// Applies what the audio thread reported since the last frame, then
    /// refreshes the peaks.
    ///
    /// Returns true if anything on screen changed.
    pub fn update(&mut self) -> bool {
        // Monotonic time is used for frame-rate independent peak decay.
        // Suspend/resume jumps are acceptable here as they simply advance
        // the decay, causing peaks to drop to zero faster after wake.
        let now = glib::monotonic_time() as u64;

        let mut dirty = false;

        while let Some(msg) = self.take_msg() {
            match msg {
                TxMessage::DefaultSinkName(sink) => self.update_default(sink),
                TxMessage::StreamUpdate(t, data) => self.update_stream(t, *data),
                TxMessage::StreamRemove(t, ind) => self.remove_stream(t, ind),
                TxMessage::ConnectFailed(reason) => {
                    self.error = Some(PulseError::ConnectionFailed(reason));
                }
            }
            dirty = true;
        }

        for streams in [&mut self.sinks, &mut self.sink_inputs] {
            for stream in streams.values_mut() {
                dirty |= stream.poll_peak(now);
            }
        }

        dirty
    }

    fn take_msg(&self) -> Option<TxMessage> {
        self.msg_rx.try_recv().ok()
    }

    // --- Accessors for immutable data ---

    pub fn get_sinks(&self) -> &HashMap<u32, StreamData> {
        &self.sinks
    }

    pub fn get_sink_inputs(&self) -> &HashMap<u32, StreamData> {
        &self.sink_inputs
    }

    /// Enable or disable VU peak monitoring.
    pub fn set_vu_enabled(&mut self, enabled: bool) {
        self.vu_enabled.store(enabled, Ordering::Relaxed);
        self.send(Command::SetVu(enabled));
    }

    pub fn is_vu_enabled(&self) -> bool {
        self.vu_enabled.load(Ordering::Relaxed)
    }

    // --- Private internal logic ---

    fn update_default(&mut self, sink_name: String) {
        self.default_sink_name = Some(sink_name);
        self.resolve_default();
    }

    /// Which sink the tray icon, the wheel and the OSD should act on.
    ///
    /// The name and the list arrive as two messages, in whichever order the
    /// server answers, so the pair is recomputed on every change to either side
    /// instead of being matched once. An unresolved index is `u32::MAX`, which
    /// every lookup reads as "no sink", so a single-shot match used to leave the
    /// tray dead for the life of the process.
    fn resolve_default(&mut self) {
        self.default_sink = self
            .default_sink_name
            .as_deref()
            .and_then(|name| {
                self.sinks
                    .iter()
                    .find(|(_, v)| v.data.name == name)
                    .map(|(i, _)| *i)
            })
            .unwrap_or(u32::MAX);
        self.active_sink = self.default_sink;
    }

    fn update_stream(&mut self, t: StreamType, stream_data: TxStreamData) {
        let data = stream_data.data;
        let index = data.index;
        let is_sink = matches!(t, StreamType::Sink);

        let entry = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        match entry {
            Some(stream) => stream.data = data,
            None => {
                tracing::debug!(
                    ?t,
                    index,
                    rows = self.sinks.len() + self.sink_inputs.len(),
                    "stream added to the cache"
                );
                let peak = Arc::new(AtomicU32::new(0));
                self.send(Command::OpenMonitor {
                    t,
                    index,
                    monitor_index: stream_data.monitor_index,
                    peak: Arc::clone(&peak),
                });

                let stream = StreamData {
                    data,
                    peak: 0,
                    peak_cell: peak,
                    peak_time: glib::monotonic_time() as u64,
                };

                match t {
                    StreamType::Sink => self.sinks.insert(index, stream),
                    StreamType::SinkInput => self.sink_inputs.insert(index, stream),
                };
            }
        }

        if is_sink {
            self.resolve_default();
        }
    }

    fn remove_stream(&mut self, t: StreamType, index: u32) {
        tracing::debug!(?t, index, "stream dropped from the cache");
        self.send(Command::CloseMonitor { t, index });

        match t {
            StreamType::Sink => {
                self.sinks.remove(&index);
                self.resolve_default();
            }
            StreamType::SinkInput => {
                self.sink_inputs.remove(&index);
            }
        }
    }
}

// Clean up the audio thread when the controller goes away.
impl Drop for Pulse {
    fn drop(&mut self) {
        // The thread drops the context and every monitor stream on its way out,
        // which is the only place allowed to touch them.
        let _ = self.cmd_tx.send(Command::Quit);
    }
}

impl Default for Pulse {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pulse::types::{MeterData, TxStreamData};

    fn meter(index: u32) -> TxStreamData {
        TxStreamData {
            data: MeterData {
                t: StreamType::Sink,
                index,
                ..Default::default()
            },
            monitor_index: index + 1,
        }
    }

    #[test]
    fn a_peak_written_by_the_audio_thread_reaches_the_cache() {
        let mut pulse = Pulse::new();
        // Keep both halves: update() answers a new stream with an OpenMonitor.
        let (_cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        msg_tx
            .send(TxMessage::StreamUpdate(
                StreamType::Sink,
                Box::new(meter(7)),
            ))
            .unwrap();
        assert!(pulse.update());

        let cell = pulse.get_sinks()[&7].peak_cell.clone();
        assert_eq!(pulse.get_sinks()[&7].peak, 0);

        // What the monitor read callback does on the audio thread.
        cell.fetch_max(1234, Ordering::Relaxed);
        assert!(pulse.update());
        assert_eq!(pulse.get_sinks()[&7].peak, 1234);
    }

    #[test]
    fn a_removed_stream_asks_for_its_monitor_back() {
        let mut pulse = Pulse::new();
        let (cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        msg_tx
            .send(TxMessage::StreamUpdate(
                StreamType::Sink,
                Box::new(meter(7)),
            ))
            .unwrap();
        pulse.update();
        assert!(matches!(
            cmd_rx.recv().unwrap(),
            Command::OpenMonitor { index: 7, .. }
        ));

        msg_tx
            .send(TxMessage::StreamRemove(StreamType::Sink, 7))
            .unwrap();
        pulse.update();
        assert!(matches!(
            cmd_rx.recv().unwrap(),
            Command::CloseMonitor { index: 7, .. }
        ));
        assert!(pulse.get_sinks().is_empty());
    }

    fn sink(index: u32, name: &str) -> TxStreamData {
        TxStreamData {
            data: MeterData {
                t: StreamType::Sink,
                index,
                name: name.into(),
                ..Default::default()
            },
            monitor_index: index,
        }
    }

    #[test]
    fn the_default_name_can_arrive_before_the_list() {
        let mut pulse = Pulse::new();
        let (_cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        msg_tx
            .send(TxMessage::DefaultSinkName("out.52".into()))
            .unwrap();
        msg_tx
            .send(TxMessage::StreamUpdate(
                StreamType::Sink,
                Box::new(sink(52, "out.52")),
            ))
            .unwrap();
        pulse.update();

        assert_eq!(pulse.active_sink, 52);
        assert_eq!(pulse.default_sink, 52);
    }

    #[test]
    fn the_default_name_can_arrive_after_the_list() {
        let mut pulse = Pulse::new();
        let (_cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        msg_tx
            .send(TxMessage::StreamUpdate(
                StreamType::Sink,
                Box::new(sink(52, "out.52")),
            ))
            .unwrap();
        msg_tx
            .send(TxMessage::DefaultSinkName("out.52".into()))
            .unwrap();
        pulse.update();

        assert_eq!(pulse.active_sink, 52);
    }

    #[test]
    fn a_default_sink_the_list_does_not_have_stays_unresolved() {
        let mut pulse = Pulse::new();
        let (_cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        msg_tx
            .send(TxMessage::StreamUpdate(
                StreamType::Sink,
                Box::new(sink(52, "out.52")),
            ))
            .unwrap();
        msg_tx
            .send(TxMessage::DefaultSinkName("somewhere.else".into()))
            .unwrap();
        pulse.update();

        assert_eq!(pulse.active_sink, u32::MAX);
    }

    #[test]
    fn the_active_sink_follows_the_server() {
        let mut pulse = Pulse::new();
        let (_cmd_rx, msg_tx) = pulse.thread_halves.take().unwrap();

        for (index, name) in [(52, "out.52"), (53, "out.53")] {
            msg_tx
                .send(TxMessage::StreamUpdate(
                    StreamType::Sink,
                    Box::new(sink(index, name)),
                ))
                .unwrap();
        }
        msg_tx
            .send(TxMessage::DefaultSinkName("out.52".into()))
            .unwrap();
        pulse.update();
        assert_eq!(pulse.active_sink, 52);

        msg_tx
            .send(TxMessage::DefaultSinkName("out.53".into()))
            .unwrap();
        pulse.update();
        assert_eq!(pulse.active_sink, 53);

        // A sink that disappears takes the default with it, until the server
        // names a new one.
        msg_tx
            .send(TxMessage::StreamRemove(StreamType::Sink, 53))
            .unwrap();
        pulse.update();
        assert_eq!(pulse.active_sink, u32::MAX);
    }
}
