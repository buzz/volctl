//! The thread that owns every PulseAudio object.
//!
//! `libpulse` shares its context, streams and operations between the thread
//! that calls it and the thread its mainloop runs callbacks on. The contract is
//! a lock that nothing checks, which makes every extra caller a chance to race
//! an object's internals. So there is exactly one caller thread: this one. The
//! GTK side sends `Command`s here and never holds a PulseAudio object, so the
//! lock rules have a single client and `Rc` never crosses a thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use libpulse::callbacks::ListResult;
use libpulse::context::introspect::{SinkInfo, SinkInputInfo};
use libpulse::context::subscribe::{Facility, InterestMaskSet, Operation};
use libpulse::context::{Context, FlagSet as CtxFlagSet, State as ContextState};
use libpulse::mainloop::threaded::Mainloop;
use libpulse::proplist::{Proplist, properties};
use libpulse::stream::Stream;
use libpulse::volume::ChannelVolumes;

use super::monitor;
use super::types::{
    Command, Dirty, Kind, MeterData, StreamType, Tombstones, TxMessage, TxStreamData,
};
use crate::constants::APP_NAME;
use crate::errors::PulseError;

/// How long the audio thread waits for the context to leave the connecting
/// states. PipeWire usually answers in single-digit milliseconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the audio thread until the client drops its half of the command
/// channel or sends `Command::Quit`.
pub fn run(
    commands: Receiver<Command>,
    cmd_tx: Sender<Command>,
    msg_tx: Sender<TxMessage>,
    vu_enabled: Arc<AtomicBool>,
    dirty: Arc<Dirty>,
) {
    match Owner::connect(cmd_tx, msg_tx.clone(), vu_enabled, dirty) {
        Ok(owner) => owner.serve(commands),
        Err(e) => {
            tracing::error!(error = %e, "PulseAudio connection failed");
            let _ = msg_tx.send(TxMessage::ConnectFailed(e.to_string()));
        }
    }
}

struct Owner {
    mainloop: Rc<RefCell<Mainloop>>,
    /// Taken on shutdown so the context can be released under the mainloop lock.
    context: Option<Rc<RefCell<Context>>>,
    cmd_tx: Sender<Command>,
    msg_tx: Sender<TxMessage>,
    vu_enabled: Arc<AtomicBool>,
    /// What the subscription callback left behind for us to look at.
    dirty: Arc<Dirty>,
    monitors: HashMap<(StreamType, u32), Rc<RefCell<Stream>>>,
    /// Streams that were still being created when we retired them. They cannot be
    /// released yet without stranding a node on the server, so they wait here for
    /// their state callback to send `Command::ReleaseParked`.
    parked: Vec<Rc<RefCell<Stream>>>,
    gone: Tombstones,
}

impl Owner {
    /// Builds the mainloop and context, connects, and subscribes to events.
    fn connect(
        cmd_tx: Sender<Command>,
        msg_tx: Sender<TxMessage>,
        vu_enabled: Arc<AtomicBool>,
        dirty: Arc<Dirty>,
    ) -> Result<Self, PulseError> {
        let mut proplist = Proplist::new().ok_or(PulseError::ContextInit)?;
        proplist
            .set_str(properties::APPLICATION_NAME, APP_NAME)
            .map_err(|_| PulseError::ContextInit)?;

        let mainloop = Rc::new(RefCell::new(
            Mainloop::new().ok_or(PulseError::MainloopInit)?,
        ));

        // libpulse names the client after this argument and lets it win over the
        // proplist entry above, so both have to agree.
        let context = Rc::new(RefCell::new(
            Context::new_with_proplist(&*mainloop.borrow(), APP_NAME, &proplist)
                .ok_or(PulseError::ContextInit)?,
        ));

        let mut owner = Owner {
            mainloop,
            context: Some(context),
            cmd_tx,
            msg_tx,
            vu_enabled,
            dirty,
            monitors: HashMap::new(),
            parked: Vec::new(),
            gone: Tombstones::default(),
        };

        owner.await_ready()?;
        owner.subscribe();
        owner.fetch_all();
        Ok(owner)
    }

    /// Connects the context and blocks until it is usable.
    ///
    /// The state callback runs on the PulseAudio thread, so it only flags the
    /// change on a condvar: it must not borrow the context or the mainloop,
    /// which this thread holds while it waits. Its locks tolerate poisoning,
    /// because a panic there would be an abort inside a C callback.
    fn await_ready(&self) -> Result<(), PulseError> {
        let woken = Arc::new(std::sync::Mutex::new(false));
        let cvar = Arc::new(std::sync::Condvar::new());

        {
            let mut ctx = self.context().borrow_mut();
            let (flag, cvar) = (Arc::clone(&woken), Arc::clone(&cvar));

            ctx.set_state_callback(Some(Box::new(move || {
                *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
                cvar.notify_all();
            })));

            ctx.connect(None, CtxFlagSet::NOFLAGS, None).map_err(|e| {
                PulseError::ConnectionFailed(
                    e.to_string().unwrap_or_else(|| "Unknown error".into()),
                )
            })?;
        }

        {
            let mut ml = self.mainloop.borrow_mut();
            ml.lock();
            ml.start().map_err(|_| PulseError::MainloopStart)?;
            ml.unlock();
        }

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let result = loop {
            let state = {
                let mut ml = self.mainloop.borrow_mut();
                ml.lock();
                let s = self.context().borrow().get_state();
                ml.unlock();
                s
            };

            match state {
                ContextState::Ready => break Ok(()),
                ContextState::Failed | ContextState::Terminated => {
                    break Err(PulseError::SessionTerminated);
                }
                _ => {
                    let mut flag = woken.lock().unwrap_or_else(PoisonError::into_inner);
                    if !*flag {
                        let (guard, timed_out) = cvar
                            .wait_timeout(flag, Duration::from_millis(100))
                            .map_err(|_| PulseError::SessionTerminated)?;
                        if timed_out.timed_out() && Instant::now() > deadline {
                            break Err(PulseError::ConnectionFailed(format!(
                                "still connecting after {} s",
                                CONNECT_TIMEOUT.as_secs()
                            )));
                        }
                        flag = guard;
                    }
                    *flag = false;
                }
            }
        };

        // The context state is of no further interest once we are connected.
        self.with_locked(|ctx| ctx.set_state_callback(None));

        if result.is_err() {
            self.mainloop.borrow_mut().stop();
        }
        result
    }

    /// Run `f` against the context with the mainloop locked.
    ///
    /// libpulse dispatches context and stream callbacks on its own thread under
    /// that lock, so every call that queues an operation or swaps a callback has
    /// to take it too.
    fn with_locked<R>(&self, f: impl FnOnce(&mut Context) -> R) -> R {
        let mut mainloop = self.mainloop.borrow_mut();
        mainloop.lock();
        let result = f(&mut self.context().borrow_mut());
        mainloop.unlock();
        result
    }

    fn context(&self) -> &RefCell<Context> {
        self.context
            .as_ref()
            .expect("the context lives until shutdown takes it")
    }

    /// Binds listeners to server events.
    ///
    /// The callback runs on the PulseAudio thread, where it may not touch the
    /// context, so it records what changed and lets this thread do the work.
    fn subscribe(&mut self) {
        let cmd = self.cmd_tx.clone();
        let dirty = self.dirty.clone();

        self.with_locked(|context| {
            context.subscribe(
                InterestMaskSet::SERVER | InterestMaskSet::SINK | InterestMaskSet::SINK_INPUT,
                |_| (),
            );

            context.set_subscribe_callback(Some(Box::new(move |facility, operation, index| {
                // True means no wake-up is pending yet, so one command covers
                // everything this burst brings.
                let first = match (facility, operation) {
                    (Some(Facility::Server), _) => dirty.mark_server(),
                    (Some(Facility::Sink), Some(Operation::Removed)) => {
                        dirty.mark(StreamType::Sink, index, Kind::Gone)
                    }
                    (Some(Facility::Sink), Some(Operation::New)) => {
                        dirty.mark(StreamType::Sink, index, Kind::Fresh)
                    }
                    (Some(Facility::Sink), Some(_)) => {
                        dirty.mark(StreamType::Sink, index, Kind::Changed)
                    }
                    (Some(Facility::SinkInput), Some(Operation::Removed)) => {
                        dirty.mark(StreamType::SinkInput, index, Kind::Gone)
                    }
                    (Some(Facility::SinkInput), Some(Operation::New)) => {
                        dirty.mark(StreamType::SinkInput, index, Kind::Fresh)
                    }
                    (Some(Facility::SinkInput), Some(_)) => {
                        dirty.mark(StreamType::SinkInput, index, Kind::Changed)
                    }
                    _ => false,
                };
                tracing::debug!(?facility, ?operation, index, first, "pulse event");
                if first {
                    let _ = cmd.send(Command::Drain);
                }
            })));
        });
    }

    /// Looks at everything the server reported since the last pass.
    fn drain_dirty(&mut self) {
        let (entries, server) = self.dirty.take();
        tracing::debug!(?entries, server, "drain");

        if server {
            self.refresh_server();
        }

        for ((t, index), kind) in entries {
            let key = (t, index);
            match kind {
                Kind::Changed => self.refresh(t, index),
                Kind::Fresh => {
                    self.gone.created(key);
                    self.refresh(t, index);
                }
                // The client closes the monitor when it drops the row, so a
                // removal is a message rather than work for this thread.
                Kind::Gone => {
                    self.gone.removed(key);
                    let _ = self.msg_tx.send(TxMessage::StreamRemove(t, index));
                }
            }
        }

        // Any wake will do, not just the parked stream's own state callback: a
        // missed one would otherwise hold a stream for the rest of the session.
        if !self.parked.is_empty() {
            self.release_parked();
        }
    }

    fn serve(mut self, commands: Receiver<Command>) {
        for command in commands {
            match command {
                Command::SetVolume { t, index, volumes } => self.set_volume(t, index, &volumes),
                Command::SetMuted { t, index, mute } => self.set_muted(t, index, mute),
                Command::OpenMonitor {
                    t,
                    index,
                    monitor_index,
                    peak,
                } => self.open_monitor(t, index, monitor_index, peak),
                Command::CloseMonitor { t, index } => self.close_monitor(t, index),
                Command::ReleaseParked => self.release_parked(),
                Command::ApplyVu { t, index } => {
                    // open_monitor inserts a successfully created stream before
                    // returning, and this thread cannot dequeue ApplyVu until
                    // then. Re-read the current state rather than carrying a
                    // snapshot: a stale notification may name a newer stream
                    // with the same key.
                    let enabled = self.vu_enabled.load(Ordering::Relaxed);
                    if let Some(stream) = self.monitors.get(&(t, index)) {
                        monitor::set_vu_enabled(&self.mainloop, std::iter::once(stream), enabled);
                    }
                }
                Command::Drain => self.drain_dirty(),
                Command::SetVu(enabled) => {
                    self.vu_enabled.store(enabled, Ordering::Relaxed);
                    monitor::set_vu_enabled(&self.mainloop, self.monitors.values(), enabled);
                }
                Command::Quit => break,
            }
        }

        self.shutdown();
    }

    // --- Introspection ---

    fn fetch_all(&mut self) {
        let tx = self.msg_tx.clone();
        self.with_locked(|ctx| {
            ctx.introspect().get_sink_info_list(move |res| {
                if let ListResult::Item(item) = res {
                    send_sink_info(&tx, item)
                }
            });
        });
        self.refresh_server();

        let tx = self.msg_tx.clone();
        self.with_locked(|ctx| {
            ctx.introspect().get_sink_input_info_list(move |res| {
                if let ListResult::Item(item) = res {
                    send_sink_input_info(&tx, item)
                }
            });
        });
    }

    /// Re-reads one stream. A reply that carries nothing means the index is
    /// gone: that has to be said out loud, or a change racing a removal leaves
    /// the row and its monitor standing for the life of the process.
    fn refresh(&mut self, t: StreamType, index: u32) {
        let tx = self.msg_tx.clone();
        match t {
            StreamType::Sink => self.with_locked(move |ctx| {
                let mut found = false;
                let _ = ctx
                    .introspect()
                    .get_sink_info_by_index(index, move |res| match res {
                        ListResult::Item(item) => {
                            found = true;
                            send_sink_info(&tx, item)
                        }
                        ListResult::End | ListResult::Error if !found => {
                            let _ = tx.send(TxMessage::StreamRemove(StreamType::Sink, index));
                        }
                        _ => {}
                    });
            }),
            StreamType::SinkInput => self.with_locked(move |ctx| {
                let mut found = false;
                let _ = ctx
                    .introspect()
                    .get_sink_input_info(index, move |res| match res {
                        ListResult::Item(item) => {
                            found = true;
                            send_sink_input_info(&tx, item)
                        }
                        ListResult::End | ListResult::Error if !found => {
                            let _ = tx.send(TxMessage::StreamRemove(StreamType::SinkInput, index));
                        }
                        _ => {}
                    });
            }),
        }
    }

    fn refresh_server(&mut self) {
        let tx = self.msg_tx.clone();
        self.with_locked(|ctx| {
            ctx.introspect().get_server_info(move |item| {
                if let Some(name) = &item.default_sink_name {
                    let _ = tx.send(TxMessage::DefaultSinkName(name.clone().into_owned()));
                }
            });
        });
    }

    // --- Controls ---

    fn set_volume(&self, t: StreamType, index: u32, volumes: &ChannelVolumes) {
        // Fire-and-forget: dropping the Operation only releases our reference,
        // libpulse keeps one until the operation completes.
        self.with_locked(|ctx| {
            let mut introspect = ctx.introspect();
            match t {
                StreamType::Sink => {
                    let _ = introspect.set_sink_volume_by_index(index, volumes, None);
                }
                StreamType::SinkInput => {
                    let _ = introspect.set_sink_input_volume(index, volumes, None);
                }
            }
        });
    }

    fn set_muted(&self, t: StreamType, index: u32, mute: bool) {
        self.with_locked(|ctx| {
            let mut introspect = ctx.introspect();
            match t {
                StreamType::Sink => {
                    let _ = introspect.set_sink_mute_by_index(index, mute, None);
                }
                StreamType::SinkInput => {
                    let _ = introspect.set_sink_input_mute(index, mute, None);
                }
            }
        });
    }

    // --- Monitor streams (peak detection) ---

    fn open_monitor(
        &mut self,
        t: StreamType,
        index: u32,
        monitor_index: u32,
        peak: Arc<AtomicU32>,
    ) {
        self.close_monitor(t, index);
        let key = (t, index);

        // The row this open came from can have been rebuilt by an introspection
        // reply that arrived after the server had already reported the stream
        // gone. Tapping it would strand a node the daemon cannot be told about
        // any more, so the meter stays dark for a stream that is not there.
        if self.gone.refuses(key) {
            tracing::debug!(?t, index, "refused to tap a stream the server removed");
            return;
        }

        match monitor::create_monitor_stream(
            self.context(),
            &self.mainloop,
            t,
            index,
            monitor_index,
            monitor::MonitorOptions {
                peak: &peak,
                vu_enabled: &self.vu_enabled,
                wake: self.cmd_tx.clone(),
            },
        ) {
            Ok(stream) => {
                self.monitors.insert(key, stream);
                tracing::debug!(?t, index, held = self.monitors.len(), "open monitor");
            }
            Err(e) => {
                // The row stays in the list, only its meter goes dark.
                tracing::error!(error = %e, "Could not open monitor stream");
            }
        }
    }

    fn close_monitor(&mut self, t: StreamType, index: u32) {
        // The map gives up the only strong reference, so the stream is freed
        // here, under the lock, rather than whenever a borrow happens to end.
        let stream = self.monitors.remove(&(t, index));
        tracing::debug!(
            ?t,
            index,
            found = stream.is_some(),
            held = self.monitors.len(),
            "close monitor"
        );
        if let Some(stream) = stream
            && let Some(stream) =
                monitor::release_monitor_stream(&self.mainloop, stream, self.cmd_tx.clone())
        {
            tracing::debug!(?t, index, waiting = self.parked.len() + 1, "parked");
            self.parked.push(stream);
        }
    }

    /// Second pass at the streams that were still being created when retired.
    fn release_parked(&mut self) {
        let waiting = std::mem::take(&mut self.parked);
        for stream in waiting {
            if let Some(stream) =
                monitor::release_monitor_stream(&self.mainloop, stream, self.cmd_tx.clone())
            {
                self.parked.push(stream);
            }
        }
        if !self.parked.is_empty() {
            tracing::debug!(waiting = self.parked.len(), "still parked");
        }
    }

    fn shutdown(&mut self) {
        let context = self.context.take().expect("connected context to release");
        let monitors = std::mem::take(&mut self.monitors);
        let parked = std::mem::take(&mut self.parked);

        let mut ml = self.mainloop.borrow_mut();
        ml.lock();

        // Callbacks go first: libpulse frees a stream's callback data on unref,
        // and the bindings keep the closures in the wrappers dropped below.
        for stream in monitors.values() {
            let mut stream = stream.borrow_mut();
            stream.set_read_callback(None);
            stream.set_state_callback(None);
        }
        // Parked streams may still have a state callback waiting for release,
        // and by now the context is going away, so there is nothing left to wait for.
        for stream in &parked {
            let mut stream = stream.borrow_mut();
            stream.set_read_callback(None);
            stream.set_state_callback(None);
        }

        {
            let mut context = context.borrow_mut();
            context.set_subscribe_callback(None);
            context.disconnect();
        }

        // Everything libpulse may still reach is released with the lock held.
        // Streams first, as each holds a reference to the context.
        drop(monitors);
        drop(parked);
        drop(context);

        ml.unlock();
        self.mainloop.borrow_mut().stop();
    }
}

fn send_sink_info(tx: &Sender<TxMessage>, item: &SinkInfo<'_>) {
    let data = MeterData {
        t: StreamType::Sink,
        index: item.index,
        icon: "audio-card".to_owned(),
        name: item.name.clone().unwrap_or_default().into_owned(),
        description: item.description.clone().unwrap_or_default().into_owned(),
        volume: item.volume,
        muted: item.mute,
    };

    let _ = tx.send(TxMessage::StreamUpdate(
        StreamType::Sink,
        Box::new(TxStreamData {
            data,
            monitor_index: item.monitor_source,
        }),
    ));
}

fn send_sink_input_info(tx: &Sender<TxMessage>, item: &SinkInputInfo<'_>) {
    use super::types::get_description_from_sink_input;
    use super::types::get_icon_name_from_sink_input;

    let data = MeterData {
        t: StreamType::SinkInput,
        index: item.index,
        icon: get_icon_name_from_sink_input(&item.proplist),
        name: item.name.clone().unwrap_or_default().into_owned(),
        description: get_description_from_sink_input(item),
        volume: item.volume,
        muted: item.mute,
    };

    let _ = tx.send(TxMessage::StreamUpdate(
        StreamType::SinkInput,
        Box::new(TxStreamData {
            data,
            monitor_index: item.sink,
        }),
    ));
}
