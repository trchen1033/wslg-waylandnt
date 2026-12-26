//! Test driver: inspects and pokes the bridge's own windows, and only those.
//! Input is posted to the window, so the real mouse and keyboard stay free.
#![cfg_attr(not(windows), allow(unused))]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    win::main()
}

#[cfg(windows)]
#[path = "../clipboard.rs"]
mod clipboard;
#[cfg(windows)]
#[path = "../data.rs"]
mod data;
#[cfg(windows)]
#[path = "../image.rs"]
mod image;
#[cfg(windows)]
#[path = "../private_desktop.rs"]
mod private_desktop;

#[cfg(windows)]
mod win {
    use crate::{clipboard, data, private_desktop};
    use bridge_proto::{Contents, Kind};
    use std::{
        io::{Read, Write},
        thread::sleep,
        time::Duration,
    };
    use windows::core::{w, BOOL, HSTRING, PWSTR};
    use windows::UI::Notifications::ToastNotificationManager;
    use windows::Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
            DataExchange::*,
            LibraryLoader::GetModuleFileNameW,
            Memory::{GlobalLock, GlobalSize},
            Registry::{RegDeleteKeyW, HKEY_CURRENT_USER},
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    };

    /// Whether the window belongs to the wlhost.exe next to this program. Those
    /// of the installed WSLg hold the user's work, and must not get our input.
    unsafe fn is_ours(h: HWND) -> bool {
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let (mut path, mut n) = ([0u16; 1024], 1024);
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut n);
        let _ = CloseHandle(process);
        let mut own = [0u16; 1024];
        let own_len = GetModuleFileNameW(None, &mut own) as usize;
        let folder = |p: &[u16]| {
            let p = String::from_utf16_lossy(p).to_lowercase();
            p.trim_start_matches(r"\\?\").rsplit_once('\\').map(|(f, _)| f.to_owned())
        };
        ok.is_ok() && folder(&path[..n as usize]) == folder(&own[..own_len])
    }

    unsafe extern "system" fn find_tray(h: HWND, out: LPARAM) -> BOOL {
        let mut name = [0u16; 64];
        let n = GetClassNameW(h, &mut name) as usize;
        let found = String::from_utf16_lossy(&name[..n]) == "WlBridgeTray" && is_ours(h);
        if found {
            *(out.0 as *mut HWND) = h;
        }
        (!found).into()
    }

    /// What Explorer does for an icon in the notification area.
    /// ID shown: whether there is one; ID left|middle|right; ID key VK: for its menu;
    /// ID toast BUTTON: a click on a notification, or -1 to dismiss it
    unsafe fn tray(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
        let mut h = HWND::default();
        let _ = EnumWindows(Some(find_tray), LPARAM(&raw mut h as isize));
        let id: u16 = args[0].parse()?;
        let post = |m, w: usize, l: isize| PostMessageW(Some(h), m, WPARAM(w), LPARAM(l));
        let event = match args[1].as_str() {
            "shown" => {
                let size = size_of::<NOTIFYICONIDENTIFIER>() as u32;
                let icon = NOTIFYICONIDENTIFIER { cbSize: size, hWnd: h, uID: id as u32, ..Default::default() };
                println!("{}", !h.is_invalid() && Shell_NotifyIconGetRect(&icon).is_ok());
                return Ok(());
            }
            _ if h.is_invalid() => return Err("no window for the notification area".into()),
            "key" => {
                let key: usize = args[2].parse()?;
                post(WM_KEYDOWN, key, 1)?;
                return Ok(post(WM_KEYUP, key, 1)?);
            }
            "toast" => return Ok(post(WM_APP + 6, id as usize, args[2].parse()?)?),
            "left" => NIN_SELECT,
            "middle" => WM_MBUTTONUP,
            _ => WM_CONTEXTMENU,
        };
        const WM_TRAY: u32 = WM_APP + 5;
        Ok(post(WM_TRAY, 200 << 16 | 100, (id as isize) << 16 | event as isize)?)
    }

    /// APP: what the notification center has from an application; APP forget: remove its settings
    fn toasts(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
        let id = format!("WlBridge.{}", args[0]);
        if args.get(1).is_some_and(|a| a == "forget") {
            let key = HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{id}"));
            return Ok(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &key) }.ok()?);
        }
        for toast in ToastNotificationManager::History()?.GetHistoryWithId(&HSTRING::from(id))? {
            println!("{} {}", toast.Tag()?, toast.Content()?.GetXml()?);
        }
        Ok(())
    }

    unsafe extern "system" fn add(h: HWND, out: LPARAM) -> BOOL {
        let mut name = [0u16; 64];
        let n = GetClassNameW(h, &mut name) as usize;
        // IsWindowVisible is always false in a window station without a display.
        let visible = GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0;
        if String::from_utf16_lossy(&name[..n]).starts_with("WlBridge") && visible && is_ours(h) {
            (*(out.0 as *mut Vec<HWND>)).push(h);
        }
        true.into()
    }

    pub fn main() -> Result<(), Box<dyn std::error::Error>> {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        let private = args.first().is_some_and(|a| a == "--private");
        if private {
            private_desktop::enter()?;
            args.remove(0);
        }
        match args.first().map(String::as_str) {
            // Changes whenever anything is copied; reveals no contents.
            Some("clipseq") => {
                println!("{}", unsafe { GetClipboardSequenceNumber() });
                return Ok(());
            }
            // copy TEXT, copyfiles PATH..., paste, pastefiles; copydata and pastedata use
            // the standard input and output, for html, rtf, image, or dib alone
            Some(cmd) if cmd.starts_with("copy") || cmd.starts_with("paste") => {
                if !private {
                    return Err("needs --private".into());
                }
                let kind = match args.get(1).map(String::as_str) {
                    Some("html") => Kind::Html,
                    Some("rtf") => Kind::Rtf,
                    _ => Kind::Image,
                };
                let dib = args.get(1).is_some_and(|a| a == "dib").then(|| data::formats(Kind::Image)[1] as u32);
                let owner = unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0), w!("STATIC"), None, WINDOW_STYLE(0),
                        0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None,
                    )?
                };
                match cmd {
                    "copy" => clipboard::write(owner, &Contents { text: Some(args[1].clone()), ..Default::default() })?,
                    "copyfiles" => clipboard::write(owner, &Contents { files: args[1..].to_vec(), ..Default::default() })?,
                    // As it is, with Windows line endings.
                    "copydata" => {
                        let mut bytes = Vec::new();
                        std::io::stdin().read_to_end(&mut bytes)?;
                        if let Some(format) = dib {
                            let memory = data::Global::new(&bytes)?;
                            unsafe {
                                OpenClipboard(Some(owner))?;
                                EmptyClipboard()?;
                                SetClipboardData(format, Some(HANDLE(memory.handle().0)))?;
                                CloseClipboard()?;
                            }
                            memory.given_away();
                            return Ok(());
                        }
                        let mut contents = Contents::default();
                        match kind {
                            Kind::Html => contents.html = Some(bytes),
                            Kind::Rtf => contents.rtf = Some(bytes),
                            _ => contents.image = Some(bytes),
                        }
                        clipboard::write(owner, &contents)?;
                    }
                    "pastedata" => {
                        let bytes = match dib {
                            Some(format) => unsafe {
                                OpenClipboard(Some(owner))?;
                                let memory = HGLOBAL(GetClipboardData(format)?.0);
                                let size = GlobalSize(memory);
                                std::slice::from_raw_parts(GlobalLock(memory) as *const u8, size).to_vec()
                            },
                            None => {
                                let c = data::finish(clipboard::read(owner, kind)?);
                                c.html.or(c.rtf).or(c.image).unwrap_or_default()
                            }
                        };
                        std::io::stdout().write_all(&bytes)?;
                    }
                    "paste" => print!("{}", clipboard::read(owner, Kind::Text)?.text.unwrap_or_default().replace('\n', "\r\n")),
                    _ => print!("{}", clipboard::read(owner, Kind::Files)?.files.join("\n")),
                }
                return Ok(());
            }
            _ => {}
        }
        if args.first().is_some_and(|a| a == "toasts") {
            return toasts(&args[1..]);
        }
        if args.first().is_some_and(|a| a == "tray") {
            return unsafe { tray(&args[1..]) };
        }
        let num = |i: usize| args.get(i).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
            let mut wins = Vec::<HWND>::new();
            let _ = EnumWindows(Some(add), LPARAM(&raw mut wins as isize));
            if args.is_empty() {
                for (i, h) in wins.iter().enumerate() {
                    let (mut w, mut c) = (RECT::default(), RECT::default());
                    let _ = (GetWindowRect(*h, &mut w), GetClientRect(*h, &mut c));
                    let mut title = [0u16; 200];
                    let n = GetWindowTextW(*h, &mut title) as usize;
                    println!(
                        "{i}: {:?} at {},{} outer {}x{} client {}x{} dpi {} zoomed {} popup {}",
                        String::from_utf16_lossy(&title[..n]),
                        w.left,
                        w.top,
                        w.right - w.left,
                        w.bottom - w.top,
                        c.right,
                        c.bottom,
                        GetDpiForWindow(*h),
                        IsZoomed(*h).as_bool(),
                        GetWindowLongPtrW(*h, GWL_STYLE) as u32 & WS_POPUP.0 != 0,
                    );
                }
                return Ok(());
            }
            let h = *wins.get(num(0) as usize).ok_or("no such window")?;
            let post = |m, w: usize, l: isize| {
                let _ = PostMessageW(Some(h), m, WPARAM(w), LPARAM(l));
                sleep(Duration::from_millis(15));
            };
            let at = |x: i32, y: i32| ((y as u16 as isize) << 16) | x as u16 as isize;
            let lparam = |vk: i32| {
                let sc = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX);
                // Navigation keys share scancodes with the numeric keypad.
                let extended = sc & 0xff00 != 0 || (0x21..=0x2E).contains(&vk);
                ((sc & 0xff) << 16 | (extended as u32) << 24 | 1) as isize
            };
            match args[1].as_str() {
                "shot" => std::fs::write(&args[2], capture(h)?)?,
                // icon big|small [FILE]: prints its size, and draws it
                "icon" => {
                    let big = args[2] == "big";
                    let r = SendMessageW(h, WM_GETICON, Some(WPARAM(big as usize)), None);
                    let mut info = ICONINFO::default();
                    if r.0 == 0 || GetIconInfo(HICON(r.0 as *mut _), &mut info).is_err() {
                        return Ok(println!("none"));
                    }
                    let mut bitmap = BITMAP::default();
                    GetObjectW(info.hbmColor.into(), size_of::<BITMAP>() as i32, Some((&raw mut bitmap).cast()));
                    let size = bitmap.bmWidth;
                    let image = draw(size, size, |dc| DrawIconEx(dc, 0, 0, HICON(r.0 as *mut _), size, size, 0, None, DI_NORMAL))?;
                    println!("{size}");
                    if let Some(file) = args.get(3) {
                        std::fs::write(file, image)?;
                    }
                }
                "focus" => post(WM_SETFOCUS, 0, 0),
                "unfocus" => post(WM_KILLFOCUS, 0, 0),
                "type" => {
                    for c in args[2].chars() {
                        let vk = VkKeyScanW(c as u16) as u32;
                        let sc = MapVirtualKeyW(vk & 0xff, MAPVK_VK_TO_VSC) as isize;
                        let shift = vk & 0x100 != 0;
                        if shift {
                            post(WM_KEYDOWN, VK_SHIFT.0 as usize, 0x2A << 16 | 1);
                        }
                        post(WM_KEYDOWN, (vk & 0xff) as usize, sc << 16 | 1);
                        post(WM_KEYUP, (vk & 0xff) as usize, sc << 16 | 1 | 0xC000_0000);
                        if shift {
                            post(WM_KEYUP, VK_SHIFT.0 as usize, 0x2A << 16 | 1 | 0xC000_0000);
                        }
                    }
                }
                // The way voice typing and the emoji panel enter text.
                "packet" => {
                    for unit in args[2].encode_utf16() {
                        // Not posted: TranslateMessage would add a character.
                        SendMessageW(h, WM_KEYDOWN, Some(WPARAM(0xE7)), Some(LPARAM(1)));
                        SendMessageW(h, WM_CHAR, Some(WPARAM(unit as usize)), Some(LPARAM(1)));
                        sleep(Duration::from_millis(5));
                    }
                }
                "enter" => {
                    post(WM_KEYDOWN, 13, 0x1C << 16 | 1);
                    post(WM_KEYUP, 13, 0x1C << 16 | 1 | 0xC000_0000);
                }
                "move" => post(WM_MOUSEMOVE, 0, at(num(2), num(3))),
                // The mouse itself, for windows that keep the pointer in place
                "mouse" => post(WM_APP + 7, 1, at(num(2), num(3))),
                "area" => {
                    let size = SendMessageW(h, WM_APP + 7, Some(WPARAM(0)), None).0;
                    println!("{}x{}", size >> 16, size & 0xffff);
                }
                // A finger: 0 down, 1 move, 2 up, 3 cancel; its number, X, Y
                "touch" => post(WM_APP + 8, (num(2) | num(3) << 8) as usize, at(num(4), num(5))),
                // A pen: X, Y, contact|button|eraser as 1|2|4, pressure from 0 to 1024
                "pen" => post(WM_APP + 8, 4 | (num(4) as usize) << 16 | (num(5) as usize) << 32, at(num(2), num(3))),
                "penleave" => post(WM_APP + 8, 5, 0),
                // What the computer has: 1 a touch screen, 2 a pen
                "digitizers" => post(WM_APP + 8, 6, num(2) as isize),
                "press" => post(WM_LBUTTONDOWN, 1, at(num(2), num(3))),
                "release" => post(WM_LBUTTONUP, 0, at(num(2), num(3))),
                "click" => {
                    post(WM_MOUSEMOVE, 0, at(num(2), num(3)));
                    post(WM_LBUTTONDOWN, 1, at(num(2), num(3)));
                    sleep(Duration::from_millis(60));
                    post(WM_LBUTTONUP, 0, at(num(2), num(3)));
                }
                "rclick" => {
                    post(WM_MOUSEMOVE, 0, at(num(2), num(3)));
                    post(WM_RBUTTONDOWN, 2, at(num(2), num(3)));
                    sleep(Duration::from_millis(60));
                    post(WM_RBUTTONUP, 0, at(num(2), num(3)));
                }
                // Holds the button and moves, which makes applications start a drag.
                "pull" => {
                    post(WM_MOUSEMOVE, 0, at(num(2), num(3)));
                    post(WM_LBUTTONDOWN, 1, at(num(2), num(3)));
                    for i in 1..20 {
                        post(WM_MOUSEMOVE, 1, at(num(2) + 3 * i, num(3) + i));
                    }
                }
                // enter, over, leave, drop X Y: as if Windows reported a drag. From
                // Windows applications, it carries what is on the clipboard.
                cmd @ ("enter-drag" | "over" | "leave" | "drop") => {
                    let step = ["enter-drag", "over", "leave", "drop"].iter().position(|c| *c == cmd).unwrap();
                    let r = SendMessageW(h, WM_APP + 4, Some(WPARAM(step)), Some(LPARAM(at(num(2), num(3)))));
                    println!("{}", if r.0 == 1 { "accepted" } else { "refused" });
                }
                // key VK: any key that produces no text
                "key" => {
                    let lp = lparam(num(2));
                    post(WM_KEYDOWN, num(2) as usize, lp);
                    post(WM_KEYUP, num(2) as usize, lp | 0xC000_0000);
                }
                // Only one half of a key press.
                "down" => post(WM_KEYDOWN, num(2) as usize, lparam(num(2))),
                "up" => post(WM_KEYUP, num(2) as usize, lparam(num(2)) | 0xC000_0000),
                "wheel" => post(WM_MOUSEWHEEL, (num(2) as u16 as usize) << 16, 0),
                "ime" => {
                    let r = SendMessageW(h, WM_APP + 1, Some(WPARAM(num(2) as usize)), None);
                    println!("ime hook returned {}", r.0);
                }
                "dpi" => {
                    SendMessageW(h, WM_APP + 2, Some(WPARAM(num(2) as usize)), None);
                }
                "checkkeys" => post(WM_APP + 3, 0, 0),
                "size" => SetWindowPos(h, None, 0, 0, num(2), num(3), SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)?,
                "max" => post(WM_SYSCOMMAND, SC_MAXIMIZE as usize, 0),
                "min" => post(WM_SYSCOMMAND, SC_MINIMIZE as usize, 0),
                "restore" => post(WM_SYSCOMMAND, SC_RESTORE as usize, 0),
                "close" => post(WM_CLOSE, 0, 0),
                c => return Err(format!("unknown command {c}").into()),
            }
        }
        Ok(())
    }

    /// The window as DWM renders it, frame included, as a BMP file.
    unsafe fn capture(h: HWND) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut r = RECT::default();
        GetWindowRect(h, &mut r)?;
        const RENDER_FULL_CONTENT: u32 = 2;
        draw(r.right - r.left, r.bottom - r.top, |dc| PrintWindow(h, dc, PRINT_WINDOW_FLAGS(RENDER_FULL_CONTENT)).ok())
    }

    /// A BMP file with what `paint` draws, on black.
    unsafe fn draw(
        w: i32,
        ht: i32,
        paint: impl FnOnce(HDC) -> windows::core::Result<()>,
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        SelectObject(dc, bmp.into());
        paint(dc)?;
        let _ = GdiFlush();
        let len = (w * ht * 4) as usize;
        let mut out = b"BM".to_vec();
        out.extend((54 + len as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(std::slice::from_raw_parts((&raw const info.bmiHeader).cast::<u8>(), 40));
        out.extend(std::slice::from_raw_parts(bits as *const u8, len));
        ReleaseDC(None, screen);
        Ok(out)
    }
}
