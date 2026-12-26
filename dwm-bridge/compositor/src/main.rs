//! A Wayland compositor that does not composite: every window becomes a native
//! Windows window, and DWM puts them on the screen. See README.md.

mod audio;
mod clipboard;
mod constraint;
mod drag;
mod host;
mod html;
mod icons;
mod keymap;
mod notifications;
mod paths;
mod scene;
mod shm;
mod state;
mod text_input;
mod touch;
mod tray;
mod typing;
mod xim;
mod xwayland;

use bridge_proto::{ImeMode, ToHost};
use smithay::{
    reexports::{
        calloop::{
            channel::{channel, Event},
            generic::Generic,
            EventLoop, Interest, LoopSignal, Mode, PostAction,
        },
        wayland_server::Display,
    },
    wayland::socket::ListeningSocketSource,
};
use state::{App, ClientState};
use std::{
    error::Error,
    io::{IsTerminal, Read},
    os::{fd::IntoRawFd, unix::fs::PermissionsExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const USAGE: &str = "\
Usage: dwm-bridge [options] [command [args...]]

Shows Wayland applications as native Windows windows. With a command, runs it
inside and exits when it does.

  --ime over|inline      over:   the input method draws its composition window at
                                 the text cursor (default)
                         inline: the application draws the composition itself
  --force-native-frame   use the Windows title bar even for applications that
                         draw their own
  --socket NAME          Wayland socket name (default: first free wayland-N)
  --xwayland-satellite PATH
                         program that runs X11 applications (default: from PATH)
  --no-xwayland          leave X11 applications to WSLg
  --wslg                 be the compositor of WSLg; WSLGd starts it like this in
                         the system distro
  --no-shared-memory     send pixels over the socket
  --host PATH            wlhost.exe to start (default: next to this program)
";

struct Options {
    ime: ImeMode,
    force_native: bool,
    socket: Option<String>,
    shared_memory: bool,
    xwayland: bool,
    satellite: Option<PathBuf>,
    host: Option<PathBuf>,
    wslg: bool,
    /// Do not steal the focus, and accept test messages. Used by test.sh.
    test: bool,
    /// Test out of sight, with a separate Windows clipboard.
    private_desktop: bool,
    command: Vec<String>,
}

fn parse_args() -> Result<Options, String> {
    let mut o = Options {
        ime: ImeMode::OverTheSpot,
        force_native: false,
        socket: None,
        shared_memory: true,
        xwayland: true,
        satellite: None,
        host: None,
        wslg: false,
        test: false,
        private_desktop: false,
        command: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--ime" => {
                o.ime = match value()?.as_str() {
                    "over" => ImeMode::OverTheSpot,
                    "inline" => ImeMode::Inline,
                    v => return Err(format!("unknown IME mode {v}")),
                }
            }
            "--force-native-frame" => o.force_native = true,
            "--socket" => o.socket = Some(value()?),
            "--no-shared-memory" => o.shared_memory = false,
            "--no-xwayland" => o.xwayland = false,
            "--xwayland-satellite" => o.satellite = Some(value()?.into()),
            "--host" => o.host = Some(value()?.into()),
            "--wslg" => o.wslg = true,
            "--test" => o.test = true,
            "--private-desktop" => o.private_desktop = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--" => o.command.extend(args.by_ref()),
            _ if a.starts_with('-') => return Err(format!("unknown option {a}")),
            _ => {
                o.command.push(a);
                o.command.extend(args.by_ref());
            }
        }
    }
    Ok(o)
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    unsafe { libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), [0u8].as_ptr().cast(), 1) };
}

/// Lets SIGINT, SIGTERM and SIGHUP end the event loop, so that files are cleaned
/// up. Handlers, unlike a signal mask, are not passed on to child processes.
fn stop_on_signals(stop: LoopSignal) -> std::io::Result<()> {
    let (mut signals, writer) = std::io::pipe()?;
    SIGNAL_PIPE.store(writer.into_raw_fd(), Ordering::Relaxed);
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe {
            // nohup asks for SIGHUP to be ignored.
            if libc::signal(s, on_signal as *const () as libc::sighandler_t) == libc::SIG_IGN {
                libc::signal(s, libc::SIG_IGN);
            }
        }
    }
    std::thread::spawn(move || {
        let _ = signals.read_exact(&mut [0]);
        stop.stop();
        stop.wakeup();
        // Do not insist on a clean exit if something is stuck.
        std::thread::sleep(Duration::from_secs(3));
        std::process::exit(1);
    });
    Ok(())
}

/// WSLGd gives up on a program that exits more than ten times in a minute. What
/// is wrong may be temporary, so do not exit that often.
const MIN_RUN_TIME: Duration = Duration::from_secs(7);

fn main() {
    let start = Instant::now();
    let options = parse_args().unwrap_or_else(|e| {
        eprint!("dwm-bridge: {e}\n\n{USAGE}");
        std::process::exit(2);
    });
    let wslg = options.wslg;
    if let Err(e) = run(options) {
        eprintln!("dwm-bridge: {e}");
        if wslg {
            std::thread::sleep(MIN_RUN_TIME.saturating_sub(start.elapsed()));
        }
        std::process::exit(1);
    }
}

fn run(options: Options) -> Result<(), Box<dyn Error>> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "dwm_bridge=info,smithay=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
    let exe_dir = std::env::current_exe()?.parent().unwrap().to_path_buf();

    let mut event_loop = EventLoop::<App>::try_new()?;
    let handle = event_loop.handle();
    let display = Display::<App>::new()?;
    stop_on_signals(event_loop.get_signal())?;
    let exe = options.host.unwrap_or_else(|| exe_dir.join("wlhost.exe"));
    let exe = if options.wslg { host::copy_to_windows(&exe)? } else { exe };
    let (host, events) = host::Host::start(&exe, options.private_desktop)?;
    host.send(ToHost::Config { ime: options.ime, no_activate: options.test, test_hooks: options.test });
    let audio = options.wslg.then(|| audio::start(&host));
    let (clipboard, copies) = clipboard::Clipboard::new();
    let (drag, drags) = drag::Drag::new();
    let root = if options.wslg { "/mnt/wslg/distro" } else { "/" };
    let distro = paths::Distro::new(root);
    let (icons, found_icons) = icons::Icons::new(root.into());
    let mut app = App::new(
        display.handle(),
        host,
        handle.clone(),
        event_loop.get_signal(),
        options.force_native,
        clipboard,
        drag,
        icons,
        distro.into(),
    );
    app.audio = audio;
    // WSL makes the /run/user of the user's distro visible here.
    let bus = options.wslg.then(|| format!("/mnt/wslg/run/user/{}/bus", unsafe { libc::getuid() }));
    app.tray = Some(tray::Tray::start(app.host.clone(), bus.clone(), root.into()));
    app.notifications = Some(notifications::Notifications::start(app.host.clone(), bus, root.into()));
    handle.insert_source(copies, |event, _, app| {
        if let Event::Msg((generation, contents)) = event {
            app.contents_copied(generation, contents);
        }
    })?;
    handle.insert_source(drags, |event, _, app| {
        if let Event::Msg((generation, contents)) = event {
            app.drag_ready(generation, contents);
        }
    })?;

    handle.insert_source(found_icons, |event, _, app| {
        if let Event::Msg((win, generation, images)) = event {
            app.icon_found(win, generation, images);
        }
    })?;

    handle.insert_source(events, |event, _, app| match event {
        Event::Msg(m) => app.host_event(m),
        Event::Closed => {
            app.host_lost = true;
            app.signal.stop();
        }
    })?;

    // /mnt/wslg is the tmpfs that both distros of the pair can see. Kept until the end,
    // so that nothing stays behind if we leave before the arena is ready.
    let handshake_dir = options
        .shared_memory
        .then(|| shm::HandshakeDir::create(format!("/mnt/wslg/dwm-bridge-{}", std::process::id())))
        .transpose()
        .inspect_err(|e| tracing::warn!("no shared memory, using the socket: {e}"))
        .unwrap_or_default();
    if let Some(dir) = &handshake_dir {
        // Until this finishes, pixels go through the socket.
        let (tx, rx) = channel();
        let helper = exe_dir.join("section-helper");
        let dir = dir.path().to_string();
        std::thread::spawn(move || tx.send(shm::Arena::create(&helper, &dir, options.wslg)));
        handle.insert_source(rx, |event, _, app| match event {
            Event::Msg(Ok(arena)) => {
                let size = shm::Arena::SIZE;
                app.host.send(ToHost::SharedMemory { name: arena.name.clone(), size });
                app.arena = Some(arena);
            }
            Event::Msg(Err(e)) => tracing::warn!("no shared memory, using the socket: {e}"),
            Event::Closed => {}
        })?;
    }

    // WSL sets the same name in the environment of the user's distro.
    let wslg_socket = || std::env::var("WAYLAND_DISPLAY").unwrap_or("wayland-0".into());
    let socket = match options.socket.or_else(|| options.wslg.then(wslg_socket)) {
        Some(name) => ListeningSocketSource::with_name(&name)?,
        None => ListeningSocketSource::new_auto()?,
    };
    let socket_name = socket.socket_name().to_os_string();
    if options.wslg {
        // The user's distro may have any number of users, with any IDs.
        let dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
        let path = PathBuf::from(dir).join(&socket_name);
        std::fs::set_permissions(path, PermissionsExt::from_mode(0o777))?;
    }
    tracing::info!("listening on {}", socket_name.to_string_lossy());
    handle.insert_source(socket, |stream, _, app| {
        if let Err(e) = app.dh.insert_client(stream, Arc::new(ClientState::default())) {
            tracing::warn!("cannot add client: {e}");
        }
    })?;
    handle.insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, app| {
        // SAFETY: the display is not dropped while the event loop runs.
        unsafe { display.get_mut().dispatch_clients(app)? };
        Ok(PostAction::Continue)
    })?;

    if options.xwayland {
        match xwayland::find(options.satellite) {
            Some(program) => match xwayland::Xwayland::new(program, socket_name.clone(), &handle) {
                Ok(x) => {
                    tracing::info!("X11 applications can use DISPLAY={}", x.name());
                    app.xwayland = Some(x);
                }
                Err(e) => tracing::warn!("no X11 support: {e}"),
            },
            None => tracing::info!("no X11 support: xwayland-satellite is not in PATH"),
        }
    }

    if let Some((program, args)) = options.command.split_first() {
        let mut child = std::process::Command::new(program)
            .args(args)
            .envs(app.xwayland.iter().flat_map(|x| x.environment()))
            .env("WAYLAND_DISPLAY", &socket_name)
            .env("XDG_SESSION_TYPE", "wayland")
            .spawn()
            .map_err(|e| format!("cannot run {program}: {e}"))?;
        let (tx, rx) = channel();
        std::thread::spawn(move || tx.send(child.wait()));
        handle.insert_source(rx, |event, _, app| {
            if let Event::Msg(_) = event {
                app.signal.stop();
            }
        })?;
    }

    event_loop.run(None, &mut app, |app| {
        app.sync_constraint();
        let _ = app.dh.flush_clients();
    })?;
    // The host exits by itself when the connection closes.
    drop(app.arena.take());
    if let Some(mut x) = app.xwayland.take() {
        x.stop();
    }
    if app.host_lost {
        return Err("the Windows side has exited".into());
    }
    Ok(())
}
