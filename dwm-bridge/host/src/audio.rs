//! Plays and records sound with WASAPI. Windows converts between our formats and
//! those of the device.
//!
//! Each Linux application gets a session of its own, so that Windows does the
//! mixing and shows the application in the volume mixer.

use bridge_proto::{ToCompositor, ToHost};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, TryRecvError},
    },
    time::{Duration, Instant},
};
use windows::{
    core::{Result, GUID, HSTRING, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Media::{Audio::*, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
        System::{Com::*, Threading::*},
    },
};

/// For tests: record what is being played, not the microphone.
pub static LOOPBACK: AtomicBool = AtomicBool::new(false);

const RATE: usize = 48000;
/// Stereo, 32 bit float.
const PLAY_FRAME: usize = 8;
const RECORD_FRAME: usize = 4;
/// Collected before playing starts. PipeWire sends 21 ms at a time, and the
/// buffer of the device takes the first 30 ms.
const RESERVE: usize = play_bytes(60);
/// Everything recorded, and what has no better name.
const NAME: &str = "Linux applications (WSLg)";
const FLAGS: u32 = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

const fn play_bytes(ms: usize) -> usize {
    RATE * ms / 1000 * PLAY_FRAME
}

struct Stream {
    client: IAudioClient,
    _session: IAudioSessionControl,
    event: HANDLE,
    enumerator: IMMDeviceEnumerator,
    flow: EDataFlow,
    device: String,
    checked: Instant,
}

impl Stream {
    /// Opens the default device, but does not start it.
    unsafe fn open(flow: EDataFlow, channels: u16, flags: u32, name: &str) -> Result<Self> {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
        // The mixer looks at a session when a stream appears in it, and shows the
        // file name of this program if there is no other name by then. So create
        // the session first.
        let id = session_id(name);
        let sessions: IAudioSessionManager = device.Activate(CLSCTX_ALL, None)?;
        let session = sessions.GetAudioSessionControl(Some(&id), 0)?;
        session.SetDisplayName(&HSTRING::from(name), std::ptr::null())?;
        session.SetGroupingParam(&id, std::ptr::null())?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: channels,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * channels as u32 * 4,
            nBlockAlign: channels * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // 30 ms, in units of 100 ns.
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, FLAGS | flags, 300_000, 0, &format, Some(&id))?;
        let event = CreateEventW(None, false, false, None)?;
        // Closes the event if anything fails from here on.
        let stream = Stream {
            client,
            _session: session,
            event,
            enumerator,
            flow,
            device: device_id(&device)?,
            checked: Instant::now(),
        };
        stream.client.SetEventHandle(event)?;
        Ok(stream)
    }

    /// Waits until the device wants or has data. False if the user has switched
    /// to another device in the meantime.
    unsafe fn wait(&mut self) -> Result<bool> {
        WaitForSingleObject(self.event, 50);
        if self.checked.elapsed() < Duration::from_secs(1) {
            return Ok(true);
        }
        self.checked = Instant::now();
        let device = self.enumerator.GetDefaultAudioEndpoint(self.flow, eConsole)?;
        Ok(device_id(&device)? == self.device)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// The same for the same name, so that Windows remembers the volume, and several
/// streams of an application share one entry in the mixer.
fn session_id(name: &str) -> GUID {
    // 128 bit FNV-1a
    let hash = name.bytes().fold(0x6c62272e07bb014262b821756295c58d_u128, |h, b| {
        (h ^ b as u128).wrapping_mul(0x0000000001000000000000000000013b)
    });
    GUID::from_u128(hash)
}

unsafe fn device_id(device: &IMMDevice) -> Result<String> {
    let id: PWSTR = device.GetId()?;
    let text = id.to_string().unwrap_or_default();
    CoTaskMemFree(Some(id.0.cast()));
    Ok(text)
}

/// What still has to be played.
#[derive(Default)]
struct Queue {
    pcm: VecDeque<u8>,
    /// Collecting a reserve, at the start and after running dry.
    filling: bool,
    /// Least amount in store since `since`.
    low: usize,
    /// `low`, when it is final.
    report: Option<usize>,
    since: Option<Instant>,
    last_data: Option<Instant>,
}

impl Queue {
    fn push(&mut self, data: &[u8], now: Instant) {
        // When there is too much, silence is what nobody will miss.
        if self.pcm.len() > RESERVE + play_bytes(20) && data.iter().all(|b| *b == 0) {
            self.last_data = Some(now);
            return;
        }
        self.pcm.extend(data);
        self.last_data = Some(now);
    }

    fn quiet_for(&self, now: Instant) -> Duration {
        self.last_data.map_or(Duration::MAX, |t| now - t)
    }

    /// The next `len` bytes. Less at the end of a sound, or if data is late.
    fn pull(&mut self, len: usize, now: Instant) -> Vec<u8> {
        if self.filling {
            // A short sound may never fill the reserve.
            if self.pcm.len() < RESERVE && self.quiet_for(now) < Duration::from_millis(60) {
                return Vec::new();
            }
            self.filling = false;
            self.since = None;
        }
        let taken: Vec<u8> = self.pcm.drain(..len.min(self.pcm.len())).collect();
        if taken.len() < len {
            self.filling = true;
        }
        // The compositor keeps the least amount steady by adjusting the speed of
        // PipeWire. This is for when that is not enough, such as after a hiccup.
        let left = self.pcm.len();
        self.low = if self.since.is_some() { self.low.min(left) } else { left };
        let since = *self.since.get_or_insert(now);
        if now - since > Duration::from_secs(1) {
            self.report = Some(self.low);
            if self.low > play_bytes(300) {
                self.pcm.drain(..(self.low - RESERVE) / PLAY_FRAME * PLAY_FRAME);
            }
            self.since = None;
        }
        taken
    }
}

pub fn playback(messages: Receiver<(ToHost, Vec<u8>)>, out: Sender<ToCompositor>) {
    let mut applications = HashMap::new();
    for (message, pcm) in messages {
        match message {
            ToHost::AudioOpen { id, name } => {
                let (tx, rx) = std::sync::mpsc::channel();
                applications.insert(id, tx);
                let out = out.clone();
                std::thread::spawn(move || application(id, &name, rx, out));
            }
            ToHost::AudioPlay { id } => {
                if let Some(tx) = applications.get(&id) {
                    let _ = tx.send(pcm);
                }
            }
            ToHost::AudioClose { id } => {
                applications.remove(&id);
            }
            _ => {}
        }
    }
}

fn application(id: u32, name: &str, data: Receiver<Vec<u8>>, out: Sender<ToCompositor>) {
    let name = if name.is_empty() { NAME } else { name };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut queue = Queue::default();
        while let Ok(first) = data.recv() {
            queue.push(&first, Instant::now());
            queue.filling = true;
            let result = play(id, name, &mut queue, &data, &out);
            let _ = out.send(ToCompositor::AudioDevice { id, open: false });
            if let Err(e) = result {
                eprintln!("wlhost: cannot play sound: {e}");
                // Maybe there is no device at the moment.
                std::thread::sleep(Duration::from_secs(1));
                while data.try_recv().is_ok() {}
                queue = Queue::default();
            }
        }
        CoUninitialize();
    }
}

/// Returns after some silence, so that the device can go to sleep, or when the
/// application is gone and everything has been played.
unsafe fn play(
    id: u32,
    name: &str,
    queue: &mut Queue,
    data: &Receiver<Vec<u8>>,
    out: &Sender<ToCompositor>,
) -> Result<()> {
    'device: loop {
        let mut stream = Stream::open(eRender, 2, 0, name)?;
        let render: IAudioRenderClient = stream.client.GetService()?;
        let size = stream.client.GetBufferSize()?;
        // In units of 100 ns.
        let device_us = (stream.client.GetStreamLatency()? / 10) as usize;
        stream.client.Start()?;
        let _ = out.send(ToCompositor::AudioDevice { id, open: true });
        // More will only come now. It would seem to be a short sound otherwise.
        queue.last_data = Some(Instant::now());
        let mut played = Instant::now();
        loop {
            let same = match stream.wait() {
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => false,
                r => r?,
            };
            if !same {
                continue 'device;
            }
            let now = Instant::now();
            let closed = loop {
                match data.try_recv() {
                    Ok(pcm) => queue.push(&pcm, now),
                    Err(e) => break e == TryRecvError::Disconnected,
                }
            };
            let queued = match stream.client.GetCurrentPadding() {
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => continue 'device,
                r => r?,
            };
            if queued > 0 {
                played = now;
            }
            // An empty buffer means that Windows has fetched the end, not that it
            // has been heard.
            let done = if closed {
                now - played > Duration::from_millis(100)
            } else {
                queue.quiet_for(now) > Duration::from_secs(3)
            };
            if queue.pcm.is_empty() && done {
                return Ok(());
            }
            let room = (size - queued) as usize;
            let pcm = queue.pull(room * PLAY_FRAME, now);
            let frames = pcm.len() / PLAY_FRAME;
            if frames > 0 {
                let target = render.GetBuffer(frames as u32)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr(), target, frames * PLAY_FRAME);
                render.ReleaseBuffer(frames as u32, 0)?;
            }
            if let Some(low) = queue.report.take() {
                let us = |bytes: usize| bytes / PLAY_FRAME * 1_000_000 / RATE;
                let stored = us(queue.pcm.len()) + us(size as usize * PLAY_FRAME) + device_us;
                let _ = out.send(ToCompositor::AudioTiming {
                    id,
                    reserve_us: us(low) as u32,
                    latency_us: stored as u32,
                });
            }
        }
    }
}

pub fn recording(wanted: Receiver<bool>, out: Sender<ToCompositor>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        while let Ok(mut on) = wanted.recv() {
            while on {
                if let Err(e) = record(&wanted, &out, &mut on) {
                    // No microphone, or not allowed in the Windows privacy settings.
                    eprintln!("wlhost: cannot record sound: {e}");
                    match wanted.recv_timeout(Duration::from_secs(2)) {
                        Ok(v) => on = v,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(_) => return,
                    }
                }
            }
        }
    }
}

/// The microphone is in use only while this runs.
unsafe fn record(wanted: &Receiver<bool>, out: &Sender<ToCompositor>, on: &mut bool) -> Result<()> {
    let mut stream = if LOOPBACK.load(Ordering::Relaxed) {
        Stream::open(eRender, 1, AUDCLNT_STREAMFLAGS_LOOPBACK, NAME)?
    } else {
        Stream::open(eCapture, 1, 0, NAME)?
    };
    let capture: IAudioCaptureClient = stream.client.GetService()?;
    stream.client.Start()?;
    loop {
        match wanted.try_recv() {
            Ok(v) => *on = v,
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => *on = false,
        }
        // The caller opens the new device if there is one.
        if !*on || !stream.wait()? {
            return Ok(());
        }
        while capture.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let len = frames as usize * RECORD_FRAME;
            let pcm = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                vec![0; len]
            } else {
                std::slice::from_raw_parts(data, len).to_vec()
            };
            capture.ReleaseBuffer(frames)?;
            let _ = out.send(ToCompositor::AudioRecorded { pcm });
        }
    }
}
