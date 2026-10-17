use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use libpulse::volume::{ChannelVolumes, Volume};

use crate::constants::{MAX_NATURAL_VOL, MAX_SCALE_VOL};
use crate::errors::PulseError;

mod monitor;
mod owner;
pub mod types;

use types::Command;
use types::TxMessage;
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

    /// When false, peak monitor callbacks still read and discard audio data
    /// (to prevent buffer overflow) but do not send TxMessage::Peak.
    vu_enabled: Arc<AtomicBool>,

    /// Connection failure reported by the audio thread, told to the user once.
    error: Option<PulseError>,

    pub default_sink: u32,
    pub active_sink: u32,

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
            error: None,
            default_sink: u32::MAX,
            active_sink: u32::MAX,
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

        if let Err(e) = std::thread::Builder::new()
            .name("pulse-audio".to_owned())
            .spawn(move || owner::run(cmd_rx, echo, msg_tx, vu_enabled))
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

    /// Handles queued messages from the audio thread.
    /// Returns true if the layout needs a refresh.
    pub fn update(&mut self) -> bool {
        // Monotonic time is used for frame-rate independent peak decay.
        // Suspend/resume jumps are acceptable here as they simply advance
        // the decay, causing peaks to drop to zero faster after wake.
        let now = glib::monotonic_time() as u64;

        // Phase 1: Reset peaks for streams that will receive new data this frame.
        // Streams without new peak data keep their peak (applies decay below).
        for stream in self.sinks.values_mut() {
            stream.peak = 0;
        }
        for stream in self.sink_inputs.values_mut() {
            stream.peak = 0;
        }

        let mut received = false;

        // Phase 2: Drain the channel non-blocking and apply new peak data.
        while let Some(msg) = self.take_msg() {
            received = true;
            match msg {
                TxMessage::DefaultSinkName(sink) => self.update_default(sink),
                TxMessage::StreamUpdate(t, data) => self.update_stream(t, *data),
                TxMessage::StreamRemove(t, ind) => self.remove_stream(t, ind),
                TxMessage::Peak(t, ind, peak) => self.update_peak(t, ind, peak, now),
                TxMessage::PeakZero(t, ind) => self.zero_peak(t, ind, now),
                TxMessage::ConnectFailed(reason) => {
                    self.error = Some(PulseError::ConnectionFailed(reason));
                }
            }
        }

        // Phase 3: Apply smooth linear decay to streams without new peak data.
        // Peak decreases by at most `elapsed_seconds * MAX_SCALE_VOL` per frame,
        // reaching zero in ~1 second.
        for streams in [&mut self.sinks, &mut self.sink_inputs] {
            for stream in streams.values_mut() {
                let elapsed_ms = now.saturating_sub(stream.peak_time);
                if elapsed_ms > 0 {
                    let decay_step = (elapsed_ms as f64 / 1000.0) * MAX_SCALE_VOL as f64;
                    let current = stream.peak as f64;
                    stream.peak = if current >= decay_step {
                        (current - decay_step) as u32
                    } else {
                        0
                    };
                    // Advance peak_time so decay is frame-rate independent
                    stream.peak_time = now;
                }
            }
        }

        received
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
        for (i, v) in &self.sinks {
            if v.data.name == sink_name {
                self.default_sink = *i;
                self.active_sink = *i;
                break;
            }
        }
    }

    fn update_stream(&mut self, t: StreamType, stream_data: TxStreamData) {
        let data = stream_data.data;
        let index = data.index;

        let entry = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        match entry {
            Some(stream) => stream.data = data,
            None => {
                self.send(Command::OpenMonitor {
                    t,
                    index,
                    monitor_index: stream_data.monitor_index,
                });

                let stream = StreamData {
                    data,
                    peak: 0,
                    peak_time: glib::monotonic_time() as u64,
                };

                match t {
                    StreamType::Sink => self.sinks.insert(index, stream),
                    StreamType::SinkInput => self.sink_inputs.insert(index, stream),
                };
            }
        }
    }

    fn remove_stream(&mut self, t: StreamType, index: u32) {
        self.send(Command::CloseMonitor { t, index });

        match t {
            StreamType::Sink => self.sinks.remove(&index),
            StreamType::SinkInput => self.sink_inputs.remove(&index),
        };
    }

    fn update_peak(&mut self, t: StreamType, index: u32, peak: u32, now: u64) {
        let entry = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        if let Some(entry) = entry {
            entry.peak = types::apply_peak_floor(entry.peak, peak);
            entry.peak_time = now;
        }
    }

    /// Immediately zero the peak for a stream (e.g., when the monitor stream is suspended).
    fn zero_peak(&mut self, t: StreamType, index: u32, now: u64) {
        let entry = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        if let Some(entry) = entry {
            entry.peak = 0;
            entry.peak_time = now;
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
