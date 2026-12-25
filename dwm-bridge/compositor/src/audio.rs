//! Sound for WSLg, as a client of PipeWire in the system distro.
//!
//! We provide an output and a microphone. Applications are connected to the
//! output as usual, but what arrives there is already mixed, so it is not used.
//! Each application is also connected to a node of its own, a "tap", from where
//! its sound goes to Windows separately. Windows does the mixing.
//!
//! The output is also what sets the pace of PipeWire. That makes it possible to
//! follow the clock of the Windows device, and to wait until everything is ready
//! for a new application, so that the start of its sound is neither lost nor late.

use crate::host::Host;
use bridge_proto::ToHost;
use pipewire::{
    self as pw,
    channel::Receiver,
    core::CoreRc,
    link::{Link, LinkListener, LinkState},
    main_loop::MainLoopRc,
    node::{Node, NodeListener, NodeState},
    permissions::PermissionFlags,
    properties::properties,
    registry::{GlobalObject, RegistryRc},
    spa::{
        param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS},
        pod::{serialize::PodSerializer, Object, Pod, Property, Value},
        support::system::IoFlags,
        sys as spa_sys,
        utils::{dict::DictRef, Direction, Id},
    },
    stream::{StreamFlags, StreamRc, StreamState},
    sys as pw_sys,
    types::ObjectType,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::{c_void, CString},
    io::{Error, Result},
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    ptr::{null_mut, NonNull},
    rc::Rc,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};

const RATE: u32 = 48000;
const CHANNELS: [&str; 2] = ["FL", "FR"];
const TAP_PREFIX: &str = "dwm-bridge.tap.";
/// Keeps the output and the microphone on the same clock. Otherwise recordings
/// have a gap whenever other applications start or stop playing.
const GROUP: &str = "windows";
/// An application starts without its tap if that takes longer.
const TAP_TIMEOUT: Duration = Duration::from_millis(200);
/// Windows needs about 200 ms to open the device.
const DEVICE_TIMEOUT_NS: u64 = 1_000_000_000;

/// What Windows should have in store when it is lowest.
const TARGET_RESERVE_US: f64 = 20_000.0;
/// Until Windows tells.
const TYPICAL_LATENCY_US: u32 = 80_000;

/// Microphone samples to collect before passing any on, and to keep at most.
const RECORD_RESERVE: usize = RATE as usize / 25;
const RECORD_MAX: usize = RATE as usize / 5;

pub enum Event {
    Device { id: u32, open: bool },
    Timing { id: u32, reserve_us: u32, latency_us: u32 },
    Recorded(Vec<u8>),
}

pub type Audio = pw::channel::Sender<Event>;

pub fn start(host: &Host) -> Audio {
    let (tx, mut rx) = pw::channel::channel();
    let host = host.clone();
    std::thread::spawn(move || {
        pw::init();
        loop {
            // PipeWire may still be starting, or may have been restarted.
            let (receiver, result) = run(&host, rx);
            rx = receiver;
            if let Err(e) = result {
                tracing::debug!("PipeWire: {e}");
            }
            host.send(ToHost::AudioRecord(false));
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    tx
}

type AnyError = Box<dyn std::error::Error>;

fn run(host: &Host, events: Receiver<Event>) -> (Receiver<Event>, std::result::Result<(), AnyError>) {
    let connect = || -> std::result::Result<_, AnyError> {
        let main_loop = MainLoopRc::new(None)?;
        let core = pw::context::ContextRc::new(&main_loop, None)?.connect_rc(None)?;
        Ok((main_loop, core))
    };
    let (main_loop, core) = match connect() {
        Ok(v) => v,
        Err(e) => return (events, Err(e)),
    };
    let mic = Rc::new(RefCell::new(Microphone::default()));
    let bridge = Rc::new(RefCell::new(None::<Bridge>));
    let (m, b) = (mic.clone(), bridge.clone());
    let events = events.attach(main_loop.loop_(), move |event| match event {
        Event::Recorded(pcm) => m.borrow_mut().push(&pcm),
        Event::Device { id, open } => {
            if let Some(tap) = b.borrow().as_ref().and_then(|b| b.taps.values().find(|t| t.id == id)) {
                tap.data.device.store(if open { DEVICE_OPEN } else { DEVICE_CLOSED }, Relaxed);
            }
        }
        Event::Timing { id, reserve_us, latency_us } => {
            if let Some(b) = b.borrow_mut().as_mut() {
                b.timing(id, reserve_us, latency_us);
            }
        }
    });
    let result = serve(host, &main_loop, &core, mic, &bridge);
    bridge.borrow_mut().take();
    (events.deattach(), result)
}

fn serve(
    host: &Host,
    main_loop: &MainLoopRc,
    core: &CoreRc,
    mic: Rc<RefCell<Microphone>>,
    bridge: &Rc<RefCell<Option<Bridge>>>,
) -> std::result::Result<(), AnyError> {
    let quit = main_loop.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, result, message| {
            tracing::debug!("PipeWire object {id}: {message}");
            // Others are about objects that are gone already.
            if id == pw::core::PW_ID_CORE && result == -libc::EPIPE {
                quit.quit();
            }
        })
        .register();

    let output = StreamRc::new(
        core.clone(),
        "Windows output",
        properties! {
            "media.class" => "Audio/Sink",
            "node.name" => "windows.output",
            "node.description" => "Windows",
            "node.group" => GROUP,
            "node.virtual" => "false",
            "priority.session" => "2000",
            "priority.driver" => "2000",
        },
    )?;
    let clock = Rc::new(Clock::new()?);
    let gain = Arc::new(Gain::default());
    let volume = Cell::new(Volume { channels: [1.0; 2], mute: false });
    gain.set(volume.get());
    let (c, g) = (clock.clone(), gain.clone());
    let _output_listener = output
        .add_local_listener::<()>()
        .state_changed(move |_, _, _, new| {
            tracing::debug!("sound output: {new:?}");
            c.run(new == StreamState::Streaming);
        })
        .io_changed({
            let c = clock.clone();
            move |_, _, id, area, _| {
                if id == spa_sys::SPA_IO_Position {
                    c.position.set(area.cast());
                }
            }
        })
        .control_info(move |_, _, id, control| {
            // SAFETY: valid during the callback.
            let control = unsafe { &*control };
            let values = match control.n_values {
                0 => &[],
                n => unsafe { std::slice::from_raw_parts(control.values, n as usize) },
            };
            let mut new = volume.get();
            match (id, values) {
                (spa_sys::SPA_PROP_channelVolumes, [l, r]) => new.channels = [*l, *r],
                (spa_sys::SPA_PROP_channelVolumes, [both]) => new.channels = [*both; 2],
                (spa_sys::SPA_PROP_mute, [mute, ..]) => new.mute = *mute != 0.0,
                _ => {}
            }
            volume.set(new);
            g.set(new);
        })
        // The mixed sound. Only the taps matter.
        .process(|stream, _| drop(stream.dequeue_buffer()))
        .register()?;

    let microphone = StreamRc::new(
        core.clone(),
        "Windows microphone",
        properties! {
            "media.class" => "Audio/Source",
            "node.name" => "windows.microphone",
            "node.description" => "Windows microphone",
            "node.group" => GROUP,
            "node.virtual" => "false",
            "priority.session" => "2000",
        },
    )?;
    let m = mic.clone();
    let _microphone_listener = microphone
        .add_local_listener::<()>()
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let wanted = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let Some(bytes) = data.data() else { return };
            let len = if wanted > 0 { bytes.len().min(wanted * 4) } else { bytes.len() };
            m.borrow_mut().pull(&mut bytes[..len]);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = len as u32;
        })
        .register()?;

    let registry = core.get_registry_rc()?;
    *bridge.borrow_mut() = Some(Bridge {
        host: host.clone(),
        core: core.clone(),
        registry: registry.clone(),
        output: output.clone(),
        microphone: microphone.clone(),
        recording: Rc::new(Recording { host: host.clone(), mic, active: Cell::new(0) }),
        recorders: HashMap::new(),
        clock: clock.clone(),
        gain,
        applications: HashMap::new(),
        clients: HashMap::new(),
        ports: HashMap::new(),
        links: HashMap::new(),
        taps: HashMap::new(),
        next_id: 1,
        latency_us: 0,
    });

    let (b1, b2) = (bridge.clone(), bridge.clone());
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            if let Some(b) = b1.borrow_mut().as_mut() {
                b.added(global);
            }
        })
        .global_remove(move |id| {
            if let Some(b) = b2.borrow_mut().as_mut() {
                b.removed(id);
            }
        })
        .register();

    let (b, c, o) = (bridge.clone(), clock.clone(), output.clone());
    let _timer = main_loop.loop_().add_io(clock.timer.as_raw_fd(), IoFlags::IN, move |fd: &mut RawFd| {
        let mut expirations = 0u64;
        unsafe { libc::read(*fd, (&raw mut expirations).cast(), 8) };
        if !c.running.get() {
            return;
        }
        if !o.is_driving() {
            // Something else sets the pace, at the moment.
            return c.arm(now_ns() + 50_000_000);
        }
        if let Some(b) = b.borrow().as_ref() {
            if b.is_opening_device() {
                // Nothing else is playing, so there is nothing to catch up with.
                c.next.set(now_ns());
                return c.arm(now_ns() + 1_000_000);
            }
            if b.is_waiting_for_tap() {
                return c.arm(now_ns() + 1_000_000);
            }
        }
        c.tick();
        let _ = o.trigger_process();
    });

    let (stereo, mono) = (format(&CHANNELS.map(position)), format(&[spa_sys::SPA_AUDIO_CHANNEL_MONO]));
    let latency = latency(TYPICAL_LATENCY_US);
    let pod = |bytes| Pod::from_bytes(bytes).ok_or("bad pod");
    output.connect(
        Direction::Input,
        None,
        StreamFlags::MAP_BUFFERS | StreamFlags::DRIVER,
        &mut [pod(&stereo)?, pod(&latency)?],
    )?;
    microphone.connect(Direction::Output, None, StreamFlags::MAP_BUFFERS, &mut [pod(&mono)?])?;
    tracing::info!("connected to PipeWire");
    main_loop.run();
    Err("connection lost".into())
}

fn position(channel: &str) -> u32 {
    if channel == "FR" { spa_sys::SPA_AUDIO_CHANNEL_FR } else { spa_sys::SPA_AUDIO_CHANNEL_FL }
}

fn format(positions: &[u32]) -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(positions.len() as u32);
    let mut all = [0; MAX_CHANNELS];
    all[..positions.len()].copy_from_slice(positions);
    info.set_position(all);
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    })
}

/// Tells applications how long it takes until their sound is heard, for playing
/// video in sync.
fn latency(us: u32) -> Vec<u8> {
    let ns = us as i64 * 1000;
    serialize(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamLatency,
        id: spa_sys::SPA_PARAM_Latency,
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_LATENCY_direction, Value::Id(Id(spa_sys::SPA_DIRECTION_INPUT))),
            Property::new(spa_sys::SPA_PARAM_LATENCY_minNs, Value::Long(ns)),
            Property::new(spa_sys::SPA_PARAM_LATENCY_maxNs, Value::Long(ns)),
        ],
    })
}

fn serialize(object: Object) -> Vec<u8> {
    let buffer = std::io::Cursor::new(Vec::new());
    PodSerializer::serialize(buffer, &Value::Object(object)).expect("memory is enough").0.into_inner()
}

#[derive(Clone, Copy)]
struct Volume {
    channels: [f32; 2],
    mute: bool,
}

/// How much louder the taps make the sound, since they bypass the volume of the
/// output. As the bits of an f32 for each channel.
#[derive(Default)]
struct Gain([AtomicU32; 2]);

impl Gain {
    fn set(&self, volume: Volume) {
        for (gain, v) in self.0.iter().zip(volume.channels) {
            gain.store(if volume.mute { 0.0 } else { v }.to_bits(), Relaxed);
        }
    }

    fn get(&self) -> [f32; 2] {
        self.0.each_ref().map(|g| f32::from_bits(g.load(Relaxed)))
    }
}

fn now_ns() -> u64 {
    let mut t = MaybeUninit::<libc::timespec>::uninit();
    let t = unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, t.as_mut_ptr());
        t.assume_init()
    };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Times the cycles of PipeWire, in which each node processes some sound.
struct Clock {
    timer: OwnedFd,
    running: Cell<bool>,
    /// When the next cycle is due.
    next: Cell<u64>,
    /// Above 1, PipeWire runs faster than its nominal rate.
    speed: Cell<f64>,
    /// Shared with PipeWire.
    position: Cell<*mut spa_sys::spa_io_position>,
}

impl Clock {
    fn new() -> Result<Self> {
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        Ok(Clock {
            timer: unsafe { OwnedFd::from_raw_fd(fd) },
            running: Cell::new(false),
            next: Cell::new(0),
            speed: Cell::new(1.0),
            position: Cell::new(null_mut()),
        })
    }

    fn run(&self, on: bool) {
        self.running.set(on);
        self.next.set(now_ns());
        self.arm(if on { self.next.get() } else { 0 });
    }

    /// 0 turns the timer off.
    fn arm(&self, at: u64) {
        let spec = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec {
                tv_sec: (at / 1_000_000_000) as _,
                tv_nsec: (at % 1_000_000_000) as _,
            },
        };
        unsafe { libc::timerfd_settime(self.timer.as_raw_fd(), libc::TFD_TIMER_ABSTIME, &spec, null_mut()) };
    }

    /// Prepares the cycle that is due, and sets the timer for the one after it.
    fn tick(&self) {
        let now = now_ns();
        let mut due = self.next.get();
        if now.saturating_sub(due) > 200_000_000 {
            // The computer was asleep, for example. Do not try to catch up.
            due = now;
        }
        // SAFETY: PipeWire keeps it valid, or says otherwise.
        let clock = unsafe { self.position.get().as_mut() }.map(|p| &mut p.clock);
        let (frames, rate) = match &clock {
            Some(c) if c.target_duration > 0 && c.target_rate.denom > 0 => (c.target_duration, c.target_rate.denom),
            _ => (1024, RATE),
        };
        let speed = self.speed.get();
        let period = (frames as f64 * 1e9 / rate as f64 / speed) as u64;
        let next = due + period;
        if let Some(c) = clock {
            c.nsec = due;
            c.rate = c.target_rate;
            c.position += c.duration;
            c.duration = c.target_duration;
            c.delay = 0;
            c.rate_diff = speed;
            c.next_nsec = next;
        }
        self.next.set(next);
        // A cycle is lost if the one before it has not finished.
        self.arm(next.max(now + period / 4));
    }
}

struct Port {
    node: u32,
    /// Index in `CHANNELS`
    channel: Option<usize>,
}

/// A connection from an application to the output.
struct OutputLink {
    node: u32,
    port: u32,
    channel: usize,
    since: Instant,
}

/// What we know about the objects of PipeWire. All IDs are global ones.
struct Bridge {
    host: Host,
    core: CoreRc,
    registry: RegistryRc,
    output: StreamRc,
    microphone: StreamRc,
    recording: Rc<Recording>,
    /// By the connection from the microphone
    recorders: HashMap<u32, Recorder>,
    clock: Rc<Clock>,
    gain: Arc<Gain>,
    /// Names of nodes, and the client each belongs to.
    applications: HashMap<u32, (String, Option<u32>)>,
    clients: HashMap<u32, String>,
    ports: HashMap<u32, Port>,
    links: HashMap<u32, OutputLink>,
    /// By node of the application
    taps: HashMap<u32, Tap>,
    next_id: u32,
    latency_us: u32,
}

impl Bridge {
    fn added(&mut self, global: &GlobalObject<&DictRef>) {
        let Some(props) = global.props else { return };
        let number = |key| props.get(key).and_then(|v| v.parse::<u32>().ok());
        match global.type_ {
            ObjectType::Client => {
                self.clients.insert(global.id, props.get("application.name").unwrap_or_default().into());
            }
            ObjectType::Node => {
                let name = props.get("node.name").unwrap_or_default();
                if let Some(node) = name.strip_prefix(TAP_PREFIX).and_then(|v| v.parse().ok()) {
                    if let Some(tap) = self.taps.get_mut(&node) {
                        tap.node = Some(global.id);
                    }
                    return;
                }
                let keys = ["application.name", "node.description", "node.name"];
                let name = keys.iter().filter_map(|k| props.get(k)).find(|v| !v.is_empty());
                self.applications.insert(global.id, (name.unwrap_or_default().into(), number("client.id")));
            }
            ObjectType::Port => {
                let Some(node) = number("node.id") else { return };
                let channel = props.get("audio.channel").and_then(|c| CHANNELS.iter().position(|n| *n == c));
                self.ports.insert(global.id, Port { node, channel });
                if let Some(app) = self.taps.iter().find(|(_, t)| t.node == Some(node)).map(|(app, _)| *app) {
                    self.connect_tap(app);
                }
            }
            ObjectType::Link => {
                let (Some(node), Some(port), Some(to), Some(to_port)) = (
                    number("link.output.node"),
                    number("link.output.port"),
                    number("link.input.node"),
                    number("link.input.port"),
                ) else {
                    return;
                };
                if node == self.microphone.node_id() {
                    let recorder = GlobalObject {
                        id: to,
                        permissions: PermissionFlags::empty(),
                        type_: ObjectType::Node,
                        version: pw_sys::PW_VERSION_NODE,
                        props: None::<&DictRef>,
                    };
                    match self.registry.bind::<Node, _>(&recorder) {
                        Ok(proxy) => {
                            self.recorders.insert(global.id, Recorder::new(proxy, &self.recording));
                        }
                        Err(e) => tracing::warn!("cannot record: {e}"),
                    }
                    return;
                }
                if to != self.output.node_id() {
                    return;
                }
                let Some(channel) = self.ports.get(&to_port).and_then(|p| p.channel) else { return };
                self.links.insert(global.id, OutputLink { node, port, channel, since: Instant::now() });
                self.tap(node);
                self.connect_tap(node);
            }
            _ => {}
        }
    }

    fn removed(&mut self, id: u32) {
        self.applications.remove(&id);
        self.clients.remove(&id);
        self.ports.remove(&id);
        self.recorders.remove(&id);
        if let Some(link) = self.links.remove(&id) {
            if !self.links.values().any(|l| l.node == link.node) {
                self.taps.remove(&link.node);
            } else if let Some(tap) = self.taps.get_mut(&link.node) {
                tap.links.retain(|l| (l.port, l.channel) != (link.port, link.channel));
            }
        }
    }

    fn tap(&mut self, node: u32) {
        if self.taps.contains_key(&node) {
            return;
        }
        let (name, client) = self.applications.get(&node).cloned().unwrap_or_default();
        let client = client.and_then(|c| self.clients.get(&c));
        let name = display_name(&name, client.map_or("", |c| c));
        let id = self.next_id;
        self.next_id += 1;
        tracing::debug!("sound of {name:?} (node {node}) is stream {id}");
        match Tap::new(&self.core, node, id, &self.host, &self.gain) {
            Ok(tap) => {
                self.host.send(ToHost::AudioOpen { id, name });
                self.taps.insert(node, tap);
            }
            Err(e) => tracing::warn!("no sound from {name}: {e}"),
        }
    }

    /// Connects the tap to the same ports as the output.
    fn connect_tap(&mut self, app: u32) {
        let Some(tap) = self.taps.get_mut(&app) else { return };
        let Some(node) = tap.node else { return };
        for link in self.links.values().filter(|l| l.node == app) {
            if tap.links.iter().any(|l| (l.port, l.channel) == (link.port, link.channel)) {
                continue;
            }
            let input = self.ports.iter().find(|(_, p)| p.node == node && p.channel == Some(link.channel));
            let Some((input, _)) = input else { continue };
            let result = self.core.create_object::<Link>(
                "link-factory",
                &properties! {
                    "link.output.node" => app.to_string(),
                    "link.output.port" => link.port.to_string(),
                    "link.input.node" => node.to_string(),
                    "link.input.port" => input.to_string(),
                    "link.passive" => "true",
                },
            );
            match result {
                Ok(proxy) => tap.links.push(TapLink::new(link.port, link.channel, proxy)),
                Err(e) => tracing::warn!("cannot connect to an application's sound: {e}"),
            }
        }
    }

    /// Whether the only application that plays has to wait for Windows.
    fn is_opening_device(&self) -> bool {
        let devices = || self.taps.values().map(|t| t.data.device.load(Relaxed));
        // Do not interrupt other applications. The device opens faster then.
        !devices().any(|d| d == DEVICE_OPEN)
            && devices().any(|d| d != DEVICE_CLOSED && now_ns().saturating_sub(d) < DEVICE_TIMEOUT_NS)
    }

    /// Whether the start of an application's sound would be lost.
    fn is_waiting_for_tap(&self) -> bool {
        self.links.values().any(|link| {
            let Some(tap) = self.taps.get(&link.node) else { return false };
            let tap_link = tap.links.iter().find(|l| (l.port, l.channel) == (link.port, link.channel));
            // An older one is not active when the application has paused.
            !tap_link.is_some_and(|l| l.active.get()) && link.since.elapsed() < TAP_TIMEOUT
        })
    }

    fn timing(&mut self, id: u32, reserve_us: u32, latency_us: u32) {
        let now = Instant::now();
        if let Some(tap) = self.taps.values_mut().find(|t| t.id == id) {
            tap.reserve = Some((now, reserve_us));
        }
        // All play on the same device, so the one with the least decides.
        let recent = self.taps.values().filter_map(|t| t.reserve);
        let recent = recent.filter(|(at, _)| now - *at < Duration::from_secs(2));
        if let Some(least) = recent.map(|(_, us)| us).min() {
            let error = (least as f64 - TARGET_RESERVE_US) / TARGET_RESERVE_US;
            self.clock.speed.set(1.0 - (error * 0.0005).clamp(-0.003, 0.003));
            tracing::trace!(least, latency_us, speed = self.clock.speed.get(), "sound in store");
        }
        if latency_us.abs_diff(self.latency_us) > 15_000 {
            self.latency_us = latency_us;
            let bytes = latency(latency_us);
            if let Some(pod) = Pod::from_bytes(&bytes) {
                let _ = self.output.update_params(&mut [pod]);
            }
        }
    }
}

/// What the Windows volume mixer should show.
fn display_name(node: &str, client: &str) -> String {
    let name = if node.is_empty() { client } else { node };
    // As in "PipeWire ALSA [mpv]"
    match name.split_once('[').and_then(|(_, rest)| rest.strip_suffix(']')) {
        Some(program) if name.contains("ALSA") && !program.is_empty() => program.into(),
        _ => name.into(),
    }
}

/// Switches the microphone of Windows. It must be on only while an application
/// records. Our own node says nothing about that, since it also runs when there
/// is just something playing.
struct Recording {
    host: Host,
    mic: Rc<RefCell<Microphone>>,
    active: Cell<u32>,
}

impl Recording {
    fn count(&self, change: i32) {
        let old = self.active.get();
        let new = old.saturating_add_signed(change);
        self.active.set(new);
        if (old > 0) != (new > 0) {
            tracing::debug!("microphone in use: {}", new > 0);
            *self.mic.borrow_mut() = Microphone::default();
            self.host.send(ToHost::AudioRecord(new > 0));
        }
    }
}

struct Recorder {
    active: Rc<Cell<bool>>,
    recording: Rc<Recording>,
    // Dropped before the proxy.
    _listener: NodeListener,
    _proxy: Node,
}

impl Recorder {
    fn new(proxy: Node, recording: &Rc<Recording>) -> Self {
        let active = Rc::new(Cell::new(false));
        let (a, r) = (active.clone(), recording.clone());
        let listener = proxy
            .add_listener_local()
            .info(move |info| {
                let new = matches!(info.state(), NodeState::Running);
                if a.replace(new) != new {
                    r.count(if new { 1 } else { -1 });
                }
            })
            .register();
        Recorder { active, recording: recording.clone(), _listener: listener, _proxy: proxy }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.active.replace(false) {
            self.recording.count(-1);
        }
    }
}

struct TapLink {
    port: u32,
    channel: usize,
    /// Sound can pass.
    active: Rc<Cell<bool>>,
    // Dropped before the proxy.
    _listener: LinkListener,
    _proxy: Link,
}

impl TapLink {
    fn new(port: u32, channel: usize, proxy: Link) -> Self {
        let active = Rc::new(Cell::new(false));
        let a = active.clone();
        let listener = proxy
            .add_listener_local()
            .info(move |info| a.set(matches!(info.state(), LinkState::Active)))
            .register();
        TapLink { port, channel, active, _listener: listener, _proxy: proxy }
    }
}

/// Receives the sound of one application.
struct Tap {
    /// For Windows
    id: u32,
    /// Known once PipeWire has announced it.
    node: Option<u32>,
    reserve: Option<(Instant, u32)>,
    // Dropped before the filter.
    links: Vec<TapLink>,
    filter: NonNull<pw_sys::pw_filter>,
    // PipeWire has pointers to these.
    hook: Box<spa_sys::spa_hook>,
    data: Box<TapData>,
}

const DEVICE_CLOSED: u64 = 0;
const DEVICE_OPEN: u64 = u64::MAX;

/// Used by a thread of PipeWire, hence the atomics.
struct TapData {
    /// The time when Windows has got the first sound, or one of the above.
    device: AtomicU64,
    id: u32,
    host: Host,
    gain: Arc<Gain>,
    ports: [*mut c_void; 2],
}

const _: () = {
    const fn shared<T: Sync>() {}
    // Everything in TapData but the pointers, which only that thread uses.
    shared::<(AtomicU64, Host, Arc<Gain>)>();
};

static TAP_EVENTS: pw_sys::pw_filter_events = {
    // SAFETY: null means that there is no handler.
    let mut events: pw_sys::pw_filter_events = unsafe { std::mem::zeroed() };
    events.version = pw_sys::PW_VERSION_FILTER_EVENTS;
    events.process = Some(tap_process);
    events
};

unsafe extern "C" fn tap_process(data: *mut c_void, position: *mut spa_sys::spa_io_position) {
    let (Some(data), Some(position)) = ((data as *const TapData).as_ref(), position.as_ref()) else { return };
    let frames = position.clock.duration as u32;
    let sound = data.ports.map(|port| {
        let samples = pw_sys::pw_filter_get_dsp_buffer(port, frames) as *const f32;
        (!samples.is_null()).then(|| std::slice::from_raw_parts(samples, frames as usize))
    });
    // The application is not playing at the moment.
    if sound == [None, None] {
        return;
    }
    let gain = data.gain.get();
    let mut pcm = Vec::with_capacity(frames as usize * 8);
    for i in 0..frames as usize {
        for (samples, gain) in sound.iter().zip(gain) {
            let sample = samples.map_or(0.0, |s| s[i] * gain);
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
    }
    let _ = data.device.compare_exchange(DEVICE_CLOSED, now_ns(), Relaxed, Relaxed);
    data.host.send_with(ToHost::AudioPlay { id: data.id }, pcm);
}

impl Tap {
    fn new(core: &CoreRc, app: u32, id: u32, host: &Host, gain: &Arc<Gain>) -> Result<Self> {
        // PipeWire takes ownership of these.
        let props = |entries: &[(&str, &str)]| unsafe {
            let props = pw_sys::pw_properties_new(std::ptr::null(), std::ptr::null::<c_void>());
            for (key, value) in entries {
                let (key, value) = (CString::new(*key).unwrap(), CString::new(*value).unwrap());
                pw_sys::pw_properties_set(props, key.as_ptr(), value.as_ptr());
            }
            props
        };
        let name = format!("{TAP_PREFIX}{app}");
        let node = props(&[
            ("node.name", &name),
            ("node.description", "Windows, one application"),
            // Does not keep the application, or the output, running.
            ("node.passive", "true"),
        ]);
        let filter = unsafe { pw_sys::pw_filter_new(core.as_raw_ptr(), c"tap".as_ptr(), node) };
        let filter = NonNull::new(filter).ok_or_else(Error::last_os_error)?;
        let data = TapData {
            device: AtomicU64::new(DEVICE_CLOSED),
            id,
            host: host.clone(),
            gain: gain.clone(),
            ports: [null_mut(); 2],
        };
        // From here on, dropping it cleans up.
        let mut tap = Tap {
            id,
            node: None,
            reserve: None,
            links: Vec::new(),
            filter,
            hook: Box::new(unsafe { std::mem::zeroed() }),
            data: Box::new(data),
        };
        unsafe {
            for (i, channel) in CHANNELS.iter().enumerate() {
                let port = props(&[
                    ("format.dsp", "32 bit float mono audio"),
                    ("port.name", &format!("input_{channel}")),
                    ("audio.channel", channel),
                ]);
                tap.data.ports[i] = pw_sys::pw_filter_add_port(
                    filter.as_ptr(),
                    spa_sys::SPA_DIRECTION_INPUT,
                    pw_sys::pw_filter_port_flags_PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                    1,
                    port,
                    null_mut(),
                    0,
                );
                if tap.data.ports[i].is_null() {
                    return Err(Error::last_os_error());
                }
            }
            let data = (&raw const *tap.data).cast_mut().cast();
            pw_sys::pw_filter_add_listener(filter.as_ptr(), &mut *tap.hook, &TAP_EVENTS, data);
            // On the main thread, it would find the first buffer already overwritten.
            let flags = pw_sys::pw_filter_flags_PW_FILTER_FLAG_RT_PROCESS;
            let result = pw_sys::pw_filter_connect(filter.as_ptr(), flags, null_mut(), 0);
            if result < 0 {
                return Err(Error::from_raw_os_error(-result));
            }
        }
        Ok(tap)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.links.clear();
        unsafe { pw_sys::pw_filter_destroy(self.filter.as_ptr()) };
        let _ = &self.hook;
        self.data.host.send(ToHost::AudioClose { id: self.id });
    }
}

/// What has been recorded, but not passed on.
#[derive(Default)]
struct Microphone {
    samples: VecDeque<u8>,
    ready: bool,
}

impl Microphone {
    fn push(&mut self, pcm: &[u8]) {
        self.samples.extend(pcm);
        let excess = self.samples.len().saturating_sub(RECORD_MAX * 4);
        if excess > 0 {
            // The device is faster than PipeWire, or nobody was listening.
            self.samples.drain(..excess + (RECORD_MAX - RECORD_RESERVE) * 4);
        }
        self.ready |= self.samples.len() >= RECORD_RESERVE * 4;
    }

    /// Silence if there is nothing, for example without a microphone.
    fn pull(&mut self, out: &mut [u8]) {
        let len = if self.ready { out.len().min(self.samples.len()) } else { 0 };
        for (to, from) in out.iter_mut().zip(self.samples.drain(..len)) {
            *to = from;
        }
        out[len..].fill(0);
        self.ready &= len == out.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(display_name("Firefox", "Firefox"), "Firefox");
        assert_eq!(display_name("", "mpv"), "mpv");
        assert_eq!(display_name("PipeWire ALSA [aplay]", ""), "aplay");
        assert_eq!(display_name("Song [live]", ""), "Song [live]");
    }

    #[test]
    fn microphone_reserve() {
        let mut mic = Microphone::default();
        let mut out = [9; 8];
        mic.push(&[1; 400]);
        mic.pull(&mut out);
        assert_eq!(out, [0; 8], "still collecting");
        mic.push(&vec![2; RECORD_RESERVE * 4]);
        mic.pull(&mut out);
        assert_eq!(out, [1; 8]);
        mic.push(&vec![3; RECORD_MAX * 4]);
        assert_eq!(mic.samples.len(), RECORD_RESERVE * 4);
    }
}
