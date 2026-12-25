// Copyright (c) Microsoft Corporation.
// Copyright (c) 2026 Tien-Ren Chen
// Licensed under the MIT license.
//
// Derived from WSLGd of Microsoft WSLg, https://github.com/microsoft/wslg

use std::{fmt::Arguments, time::SystemTime};

#[macro_export]
macro_rules! info { ($($arg:tt)*) => { $crate::log::print(5, format_args!($($arg)*)) }; }
#[macro_export]
macro_rules! error { ($($arg:tt)*) => { $crate::log::print(4, format_args!($($arg)*)) }; }

pub fn print(level: u8, message: Arguments) {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(now.as_secs() as libc::time_t), &mut tm) };
    // In one piece, since others write to the same file.
    let line = format!(
        "[{:02}:{:02}:{:02}.{:03}] <{level}>WSLGd: {message}\n",
        tm.tm_hour, tm.tm_min, tm.tm_sec, now.subsec_millis()
    );
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
}
