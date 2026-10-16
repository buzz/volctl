use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use libpulse::callbacks::ListResult;
use libpulse::context::introspect::{ServerInfo, SinkInfo, SinkInputInfo};
use libpulse::context::subscribe::{Facility, InterestMaskSet, Operation};
use libpulse::context::{Context, FlagSet as CtxFlagSet, State as ContextState};
use libpulse::mainloop::threaded::Mainloop;
use libpulse::proplist::{Proplist, properties};
use libpulse::stream::Stream;
use libpulse::volume::{ChannelVolumes, Volume};

use crate::constants::{MAX_NATURAL_VOL, MAX_SCALE_VOL};

/// How long `Pulse::connect` waits for the context to leave the connecting
/// states. PipeWire usually answers in single-digit milliseconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
use crate::errors::PulseError;

mod monitor;
pub mod types;

use monitor::TxMessage;
pub use types::{MeterData, StreamData, StreamType, TxStreamData};

/// The main controller for all pulse server interactions.
pub struct Pulse {
    mainloop: Rc<RefCell<Mainloop>>,
    context: Rc<RefCell<Context>>,

    tx: Sender<TxMessage>,
    rx: Receiver<TxMessage>,

    /// When false, peak monitor callbacks still read/discard audio data
    /// (to prevent buffer overflow) but do not send TxMessage::Peak.
    vu_enabled: Arc<AtomicBool>,

    pub default_sink: u32,
    pub active_sink: u32,

    sinks: HashMap<u32, StreamData>,
    sink_inputs: HashMap<u32, StreamData>,
}

impl Pulse {
    /// Creates a new pulse controller.
    pub fn new() -> Result<Self, PulseError> {
        let mut proplist = Proplist::new().ok_or(PulseError::ContextInit)?;
        proplist
            .set_str(properties::APPLICATION_NAME, "Myxer")
            .map_err(|_| PulseError::ContextInit)?;

        let mainloop = Rc::new(RefCell::new(
            Mainloop::new().ok_or(PulseError::MainloopInit)?,
        ));

        let context = Rc::new(RefCell::new(
            Context::new_with_proplist(&*mainloop.borrow(), "Myxer Context", &proplist)
                .ok_or(PulseError::ContextInit)?,
        ));

        let (tx, rx) = mpsc::channel();

        Ok(Pulse {
            mainloop,
            context,
            tx,
            rx,
            vu_enabled: Arc::new(AtomicBool::new(false)),
            default_sink: u32::MAX,
            active_sink: u32::MAX,
            sinks: HashMap::new(),
            sink_inputs: HashMap::new(),
        })
    }

    /// Initiates a connection to pulse. Blocks until success.
    pub fn connect(&mut self) -> Result<(), PulseError> {
        // 1. Set up state callback.
        //
        // The callback runs on the PulseAudio thread, so it must not touch any
        // Rust handle this thread shares: it used to borrow the context and the
        // mainloop, and a try_borrow that failed under our own borrow silently
        // dropped the wake-up. It now only flags the change and wakes the waiter
        // in step 3, which owns no borrow while it waits.
        let woken = Arc::new(Mutex::new(false));
        let cvar = Arc::new(Condvar::new());
        {
            let mut ctx = self.context.borrow_mut();
            let (flag, cvar) = (Arc::clone(&woken), Arc::clone(&cvar));

            ctx.set_state_callback(Some(Box::new(move || {
                *flag.lock().unwrap() = true;
                cvar.notify_all();
            })));

            ctx.connect(None, CtxFlagSet::NOFLAGS, None).map_err(|e| {
                PulseError::ConnectionFailed(
                    e.to_string().unwrap_or_else(|| "Unknown error".into()),
                )
            })?;
        }

        // 2. Start Mainloop
        {
            let mut ml = self.mainloop.borrow_mut();
            ml.lock();
            ml.start().map_err(|_| PulseError::MainloopStart)?;
            ml.unlock();
        }

        // 3. Wait for the context to settle, on the callback's notifications
        // rather than by polling. The 100 ms timeout is only a safety net in
        // case a state change races with the flag being cleared.
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            let state = {
                let mut ml = self.mainloop.borrow_mut();
                ml.lock();
                let s = self.context.borrow().get_state();
                ml.unlock();
                s
            };

            match state {
                ContextState::Ready => break,
                ContextState::Failed | ContextState::Terminated => {
                    self.mainloop.borrow_mut().stop();
                    return Err(PulseError::SessionTerminated);
                }
                _ => {
                    let mut flag = woken.lock().unwrap();
                    if !*flag {
                        let (guard, timed_out) = cvar
                            .wait_timeout(flag, Duration::from_millis(100))
                            .map_err(|_| PulseError::SessionTerminated)?;
                        if timed_out.timed_out() && Instant::now() > deadline {
                            self.mainloop.borrow_mut().stop();
                            return Err(PulseError::ConnectionFailed(format!(
                                "still connecting after {} s",
                                CONNECT_TIMEOUT.as_secs()
                            )));
                        }
                        flag = guard;
                    }
                    *flag = false;
                }
            }
        }

        // 4. Success
        self.with_locked(|ctx| ctx.set_state_callback(None));
        self.subscribe();
        Ok(())
    }

    /// Run `f` against the context with the mainloop locked.
    ///
    /// PulseAudio invokes context and stream callbacks on its own thread, under
    /// that lock. Any call that queues an operation or swaps a callback has to
    /// take the lock too, or it races the introspection callbacks over the
    /// bindings' internal RefCells.
    fn with_locked<R>(&self, f: impl FnOnce(&mut Context) -> R) -> R {
        let mut mainloop = self.mainloop.borrow_mut();
        mainloop.lock();
        let result = f(&mut self.context.borrow_mut());
        mainloop.unlock();
        result
    }

    /// Sets the volume of the stream.
    pub fn set_volume(&self, t: StreamType, index: u32, volumes: ChannelVolumes) {
        // The Operation is fire-and-forget: we pass None as the callback and let
        // it drop immediately. pa_operation_unref (called on Drop) only decrements
        // our reference — PulseAudio holds its own reference while processing,
        // so the operation completes correctly.
        self.with_locked(|ctx| {
            let mut introspect = ctx.introspect();
            match t {
                StreamType::Sink => {
                    let _op = introspect.set_sink_volume_by_index(index, &volumes, None);
                }
                StreamType::SinkInput => {
                    let _op = introspect.set_sink_input_volume(index, &volumes, None);
                }
            }
        });
    }

    /// Mutes or unmutes a stream.
    pub fn set_muted(&self, t: StreamType, index: u32, mute: bool) {
        // Unmuting logic: restore volume if it was zeroed
        if !mute {
            let entry = match t {
                StreamType::Sink => self.sinks.get(&index),
                StreamType::SinkInput => self.sink_inputs.get(&index),
            };

            if let Some(entry) = entry {
                // If max volume is 0, reset to 100% (MAX_NATURAL_VOL)
                if entry.data.volume.max().0 == Volume::MUTED.0 {
                    let mut volumes = ChannelVolumes::default();
                    volumes.set_len(entry.data.volume.len());
                    volumes.set(entry.data.volume.len(), Volume(MAX_NATURAL_VOL));
                    self.set_volume(t, index, volumes);
                }
            }
        };

        // Fire-and-forget: see set_volume for why dropping Operation is safe.
        self.with_locked(|ctx| {
            let mut introspect = ctx.introspect();
            match t {
                StreamType::Sink => {
                    let _op = introspect.set_sink_mute_by_index(index, mute, None);
                }
                StreamType::SinkInput => {
                    let _op = introspect.set_sink_input_mute(index, mute, None);
                }
            }
        });
    }

    /// Binds listeners to server events.
    fn subscribe(&mut self) {
        // Helper to send messages without panicking
        fn send_msg(tx: &Sender<TxMessage>, msg: TxMessage) {
            let _ = tx.send(msg); // Ignore error if receiver is dropped
        }

        // --- Callbacks ---
        // Note: These run in the PulseAudio thread. We must not panic here.

        fn tx_server(tx: &Sender<TxMessage>, item: &ServerInfo<'_>) {
            if let Some(name) = &item.default_sink_name {
                send_msg(tx, TxMessage::DefaultSinkName(name.clone().into_owned()));
            }
        }

        fn tx_sink(tx: &Sender<TxMessage>, result: ListResult<&SinkInfo<'_>>) {
            if let ListResult::Item(item) = result {
                let data = MeterData {
                    t: StreamType::Sink,
                    index: item.index,
                    icon: "audio-card".to_owned(),
                    name: item.name.clone().unwrap_or_default().into_owned(),
                    description: item.description.clone().unwrap_or_default().into_owned(),
                    volume: item.volume,
                    muted: item.mute,
                };

                send_msg(
                    tx,
                    TxMessage::StreamUpdate(
                        StreamType::Sink,
                        Box::new(TxStreamData {
                            data,
                            monitor_index: item.monitor_source,
                        }),
                    ),
                );
            }
        }

        fn tx_sink_input(tx: &Sender<TxMessage>, result: ListResult<&SinkInputInfo<'_>>) {
            if let ListResult::Item(item) = result {
                let icon = types::get_icon_name_from_sink_input(&item.proplist);
                let description = types::get_description_from_sink_input(item);

                let data = MeterData {
                    t: StreamType::SinkInput,
                    index: item.index,
                    icon,
                    name: item.name.clone().unwrap_or_default().into_owned(),
                    description,
                    volume: item.volume,
                    muted: item.mute,
                };

                send_msg(
                    tx,
                    TxMessage::StreamUpdate(
                        StreamType::SinkInput,
                        Box::new(TxStreamData {
                            data,
                            monitor_index: item.sink,
                        }),
                    ),
                );
            }
        }

        // Setup introspection and subscriptions
        let mut mainloop = self.mainloop.borrow_mut();
        mainloop.lock();

        let mut context = self.context.borrow_mut();
        let introspect = context.introspect();

        // Initial Data Fetch
        let tx = self.tx.clone();
        introspect.get_sink_info_list(move |res| tx_sink(&tx, res));
        let tx = self.tx.clone();
        introspect.get_sink_input_info_list(move |res| tx_sink_input(&tx, res));
        let tx = self.tx.clone();
        introspect.get_server_info(move |res| tx_server(&tx, res));

        // Event Subscriptions
        let tx = self.tx.clone();
        context.subscribe(
            InterestMaskSet::SERVER | InterestMaskSet::SINK | InterestMaskSet::SINK_INPUT,
            |_| (),
        );

        context.set_subscribe_callback(Some(Box::new(move |fac, op, index| {
            let tx = tx.clone();

            if let (Some(facility), Some(operation)) = (fac, op) {
                match facility {
                    Facility::Server => {
                        introspect.get_server_info(move |res| tx_server(&tx, res));
                    }
                    Facility::Sink => match operation {
                        Operation::Removed => {
                            send_msg(&tx, TxMessage::StreamRemove(StreamType::Sink, index))
                        }
                        _ => {
                            introspect.get_sink_info_by_index(index, move |res| tx_sink(&tx, res));
                        }
                    },
                    Facility::SinkInput => match operation {
                        Operation::Removed => {
                            send_msg(&tx, TxMessage::StreamRemove(StreamType::SinkInput, index))
                        }
                        _ => {
                            introspect
                                .get_sink_input_info(index, move |res| tx_sink_input(&tx, res));
                        }
                    },
                    _ => (),
                };
            }
        })));

        mainloop.unlock();
    }

    /// Handles queued messages from the pulse thread.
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
        while let Ok(msg) = self.rx.try_recv() {
            received = true;
            match msg {
                TxMessage::DefaultSinkName(sink) => self.update_default(sink),
                TxMessage::StreamUpdate(t, data) => {
                    // Log error but don't crash if stream creation fails
                    if let Err(e) = self.update_stream(t, &data) {
                        tracing::error!(error = %e, "Error updating stream");
                    }
                }
                TxMessage::StreamRemove(t, ind) => self.remove_stream(t, ind),
                TxMessage::Peak(t, ind, peak) => self.update_peak(t, ind, peak, now),
                TxMessage::PeakZero(t, ind) => self.zero_peak(t, ind, now),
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

        // Collect all monitor streams into a Vec for the monitor module
        let mut all_monitors: Vec<Rc<RefCell<Stream>>> = self
            .sinks
            .values()
            .chain(self.sink_inputs.values())
            .map(|s| s.monitor.clone())
            .collect();

        monitor::set_vu_enabled(&self.mainloop, &mut all_monitors, enabled);
    }

    pub fn is_vu_enabled(&self) -> bool {
        self.vu_enabled.load(Ordering::Relaxed)
    }

    // --- Private Internal Logic ---

    fn update_default(&mut self, sink_name: String) {
        for (i, v) in &self.sinks {
            if v.data.name == sink_name {
                self.default_sink = *i;
                self.active_sink = *i;
                break;
            }
        }
    }

    fn update_stream(
        &mut self,
        t: StreamType,
        stream_data: &TxStreamData,
    ) -> Result<(), PulseError> {
        let data = stream_data.data.clone();
        let index = data.index;

        let entry = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        if let Some(stream) = entry {
            stream.data = data;
        } else {
            let source_str = stream_data.monitor_index.to_string();
            let monitor = monitor::create_monitor_stream(
                &self.context,
                &self.mainloop,
                t,
                if t == StreamType::SinkInput {
                    None
                } else {
                    Some(&source_str)
                },
                index,
                &self.tx,
                &self.vu_enabled,
            )?;

            let stream_entry = StreamData {
                data,
                peak: 0,
                peak_time: glib::monotonic_time() as u64,
                monitor_index: stream_data.monitor_index,
                monitor,
            };

            match t {
                StreamType::Sink => self.sinks.insert(index, stream_entry),
                StreamType::SinkInput => self.sink_inputs.insert(index, stream_entry),
            };
        }
        Ok(())
    }

    fn remove_stream(&mut self, t: StreamType, index: u32) {
        let stream_opt = match t {
            StreamType::Sink => self.sinks.get_mut(&index),
            StreamType::SinkInput => self.sink_inputs.get_mut(&index),
        };

        if let Some(stream) = stream_opt {
            // Regardless of state: when a monitored app stops, the record stream
            // has usually already left Creating|Ready.
            monitor::teardown_monitor_stream(&self.mainloop, &stream.monitor);
        }

        match t {
            StreamType::Sink => self.sinks.remove(&index),
            StreamType::SinkInput => self.sink_inputs.remove(&index),
        };
    }

    fn update_peak(&mut self, t: StreamType, index: u32, peak: u32, now: u64) {
        match t {
            StreamType::Sink => {
                if let Some(e) = self.sinks.get_mut(&index) {
                    e.peak = types::apply_peak_floor(e.peak, peak);
                    e.peak_time = now;
                }
            }
            StreamType::SinkInput => {
                if let Some(e) = self.sink_inputs.get_mut(&index) {
                    e.peak = types::apply_peak_floor(e.peak, peak);
                    e.peak_time = now;
                }
            }
        };
    }

    /// Immediately zero the peak for a stream (e.g., when the monitor stream is suspended).
    fn zero_peak(&mut self, t: StreamType, index: u32, now: u64) {
        match t {
            StreamType::Sink => {
                if let Some(e) = self.sinks.get_mut(&index) {
                    e.peak = 0;
                    e.peak_time = now;
                }
            }
            StreamType::SinkInput => {
                if let Some(e) = self.sink_inputs.get_mut(&index) {
                    e.peak = 0;
                    e.peak_time = now;
                }
            }
        };
    }
}

// Clean up resources when Pulse is dropped
impl Drop for Pulse {
    fn drop(&mut self) {
        // Detach callbacks and disconnect, or they fire while we are being freed.
        for stream in self.sinks.values() {
            monitor::teardown_monitor_stream(&self.mainloop, &stream.monitor);
        }
        for stream in self.sink_inputs.values() {
            monitor::teardown_monitor_stream(&self.mainloop, &stream.monitor);
        }

        // Stop mainloop
        if let Ok(mut ml) = self.mainloop.try_borrow_mut() {
            ml.stop();
        }
    }
}
