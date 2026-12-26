//! File names on both sides, and the formats in which Linux applications
//! exchange files.

use std::{
    ffi::CString,
    fs::File,
    io::{Error, ErrorKind, Read, Result},
    os::fd::{AsRawFd, FromRawFd},
};

/// What Windows calls the files of the user's distro.
pub struct Distro {
    name: Option<String>,
    /// Where the Windows drives are mounted, without a slash at the end.
    drives: String,
}

impl Distro {
    /// `root` is where we see the root of the user's distro.
    pub fn new(root: &str) -> Self {
        // The first one is what WSL sets in the system distro.
        let name = ["WSL2_DISTRO_NAME", "WSL_DISTRO_NAME"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|n| !n.is_empty()));
        let conf = read_inside(root, "etc/wsl.conf").unwrap_or_default();
        let conf = String::from_utf8_lossy(&conf);
        Distro { name, drives: drive_mounts(&conf) }
    }

    /// None if Windows has no way to get at the file.
    fn to_windows(&self, path: &str) -> Option<String> {
        if !path.starts_with('/') {
            return None;
        }
        let escaped = escape(path);
        if let Some(rest) = escaped.strip_prefix(&self.drives).and_then(|r| r.strip_prefix('/')) {
            let (drive, rest) = rest.split_once('/').unwrap_or((rest, ""));
            if drive.len() == 1 && drive.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(format!("{}:\\{}", drive.to_uppercase(), rest.replace('/', "\\")));
            }
        }
        Some(format!("\\\\wsl.localhost\\{}{}", self.name.as_ref()?, escaped.replace('/', "\\")))
    }

    /// None for network drives and other distros, which are not mounted here.
    fn from_windows(&self, path: &str) -> Option<String> {
        let unc = match path.strip_prefix("\\\\?\\") {
            Some(long) => match long.strip_prefix("UNC\\") {
                Some(unc) => Some(unc),
                None => return self.from_drive(long),
            },
            None => path.strip_prefix("\\\\"),
        };
        let Some(unc) = unc else { return self.from_drive(path) };
        let mut parts = unc.splitn(3, '\\');
        let (server, share) = (parts.next()?, parts.next()?);
        let wsl = ["wsl.localhost", "wsl$"].iter().any(|s| server.eq_ignore_ascii_case(s));
        let ours = self.name.as_ref().is_some_and(|n| share.to_lowercase() == n.to_lowercase());
        (wsl && ours).then(|| format!("/{}", unescape(&parts.next().unwrap_or("").replace('\\', "/"))))
    }

    fn from_drive(&self, path: &str) -> Option<String> {
        let (drive, rest) = path.split_once(":\\")?;
        if drive.len() != 1 || !drive.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        let rest = rest.replace('\\', "/");
        Some(format!("{}/{}/{}", self.drives, drive.to_lowercase(), unescape(&rest)))
    }

    /// Windows paths of the files in a text/uri-list.
    pub fn files_from_uris(&self, list: &str) -> Vec<String> {
        list.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|uri| self.to_windows(&path_of(uri)?))
            .collect()
    }

    /// The opposite, one URI for each file that Linux can reach.
    pub fn uris(&self, files: &[String]) -> Vec<String> {
        files.iter().filter_map(|f| Some(uri_of(&self.from_windows(f)?))).collect()
    }
}

/// Opens a file of another root, whose symbolic links are meant to be followed there.
pub fn open_inside(root: &str, path: &str) -> Result<File> {
    let root = File::open(root)?;
    let path = CString::new(path)?;
    // SAFETY: all fields of the structure are numbers.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT;
    let size = size_of_val(&how);
    let fd = unsafe { libc::syscall(libc::SYS_openat2, root.as_raw_fd(), path.as_ptr(), &raw const how, size) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: the kernel has just given us this descriptor.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

pub fn read_inside(root: &str, path: &str) -> Result<Vec<u8>> {
    const LIMIT: u64 = 8 << 20;
    let file = open_inside(root, path)?;
    if !file.metadata()?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut data = Vec::new();
    file.take(LIMIT).read_to_end(&mut data)?;
    Ok(data)
}

/// `root` in the section `automount` of wsl.conf.
fn drive_mounts(conf: &str) -> String {
    let mut section = "";
    let mut root = "/mnt";
    for line in conf.lines().map(str::trim) {
        if let Some(s) = line.strip_prefix('[') {
            section = s.split(']').next().unwrap_or("").trim();
        } else if let Some((key, value)) = line.split_once('=') {
            if section.eq_ignore_ascii_case("automount") && key.trim().eq_ignore_ascii_case("root") {
                root = value.split('#').next().unwrap_or("").trim().trim_matches('"');
            }
        }
    }
    root.trim_end_matches('/').into()
}

/// WSL shows characters that Windows does not allow in names as private ones.
const PRIVATE: u32 = 0xf000;

fn escape(path: &str) -> String {
    let bad = |c: char| c < ' ' || "\"*:<>?|\\".contains(c);
    path.chars().map(|c| if bad(c) { char::from_u32(PRIVATE + c as u32).unwrap() } else { c }).collect()
}

fn unescape(path: &str) -> String {
    path.chars()
        .map(|c| match (c as u32).checked_sub(PRIVATE).and_then(char::from_u32) {
            Some(o) if o != '\0' && o != '/' && o.is_ascii() && escape(&o.to_string()) != o.to_string() => o,
            _ => c,
        })
        .collect()
}

fn uri_of(path: &str) -> String {
    let mut uri = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri += &format!("%{b:02X}");
        }
    }
    uri
}

/// The path in file:///path, file://host/path and file:/path.
pub fn path_of(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let path = match rest.strip_prefix("//") {
        Some(r) => &r[r.find('/')?..],
        None => rest,
    };
    let (bytes, mut out, mut i) = (path.as_bytes(), Vec::new(), 0);
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| bytes.get(i + 1..i + 3)).flatten();
        let hex = hex.filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok().filter(|p| !p.contains('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn distro(drives: &str) -> Distro {
        Distro { name: Some("My Distro".into()), drives: drives.into() }
    }

    #[test]
    fn paths_translate_both_ways() {
        for (drives, linux, windows) in [
            ("/mnt", "/mnt/c/Users/me/a b.txt", r"C:\Users\me\a b.txt"),
            ("/mnt", "/mnt/d/", r"D:\"),
            ("", "/c/x", r"C:\x"),
            ("/mnt", "/home/me/ž.txt", r"\\wsl.localhost\My Distro\home\me\ž.txt"),
            ("/mnt", "/mnt/cd/x", r"\\wsl.localhost\My Distro\mnt\cd\x"),
            ("/mnt", "/mnt/wslg/x", r"\\wsl.localhost\My Distro\mnt\wslg\x"),
            ("/mnt", "/mntc/x", r"\\wsl.localhost\My Distro\mntc\x"),
            ("/mnt", "/tmp/a:b?\\", "\\\\wsl.localhost\\My Distro\\tmp\\a\u{f03a}b\u{f03f}\u{f05c}"),
        ] {
            assert_eq!(distro(drives).to_windows(linux).as_deref(), Some(windows));
            assert_eq!(distro(drives).from_windows(windows).as_deref(), Some(linux));
        }
    }

    #[test]
    fn other_forms_of_windows_paths() {
        let d = distro("/mnt");
        assert_eq!(d.from_windows(r"\\?\C:\x").as_deref(), Some("/mnt/c/x"));
        assert_eq!(d.from_windows(r"\\WSL$\my distro\x").as_deref(), Some("/x"));
        assert_eq!(d.from_windows(r"\\?\UNC\wsl.localhost\My Distro\x").as_deref(), Some("/x"));
        for unreachable in [r"\\server\share\x", r"\\wsl.localhost\Other\x", r"\\?\Volume{1}\x", "x", ""] {
            assert_eq!(d.from_windows(unreachable), None, "{unreachable}");
        }
    }

    #[test]
    fn uri_lists() {
        let d = distro("/mnt");
        let uris = d.uris(&[r"C:\100% ž#1.txt".into(), r"\\server\x".into()]);
        assert_eq!(uris, ["file:///mnt/c/100%25%20%C5%BE%231.txt"]);
        assert_eq!(d.files_from_uris(&uris[0]), [r"C:\100% ž#1.txt"]);
        let list = "# comment\r\nfile:/mnt/c/a\r\nhttps://example.org/\r\nfile://host/mnt/c/b%\r\n\r\nfile://host\r\n";
        assert_eq!(d.files_from_uris(list), [r"C:\a", r"C:\b%"]);
        assert!(d.files_from_uris("file:///a%FF\nfile:///a%00b\nfile:///%é").len() == 1);
    }

    #[test]
    fn drives_may_be_mounted_elsewhere() {
        assert_eq!(drive_mounts(""), "/mnt");
        assert_eq!(drive_mounts("[boot]\nroot=/x\n[automount]\nenabled = true\nroot = /win/ # here\n"), "/win");
        assert_eq!(drive_mounts("[automount]\nroot=/"), "");
    }

    #[test]
    fn links_stay_inside_the_other_root() {
        let dir = std::env::temp_dir().join(format!("dwm-bridge-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("etc")).unwrap();
        std::fs::write(dir.join("etc/real"), "inside").unwrap();
        std::os::unix::fs::symlink("/etc/real", dir.join("etc/wsl.conf")).unwrap();
        let text = read_inside(dir.to_str().unwrap(), "etc/wsl.conf");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(text.unwrap(), b"inside");
    }
}
