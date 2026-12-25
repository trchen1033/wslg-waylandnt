//! Enters text into applications that have no input method interface, as key
//! presses. Characters are put on key codes that no real key uses.

use crate::{keymap, state::App};
use bridge_proto::KeyEntry;
use smithay::{
    backend::input::KeyState,
    input::keyboard::FilterResult,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::SERIAL_COUNTER,
};
use std::{collections::VecDeque, time::Duration};

const ENTER: u16 = 28;
const TAB: u16 = 15;
/// Milliseconds that applications have to look up a key before it is reused.
const SETTLE: u32 = 200;

#[derive(Default)]
pub struct Typing {
    layout: Vec<KeyEntry>,
    /// What each spare key produces, and when it was last pressed.
    spare: Vec<(char, u32)>,
    queue: VecDeque<char>,
    waiting: bool,
}

impl Typing {
    /// Finds keys for as much of the queue as possible now. The flag tells
    /// whether some of them are new.
    fn assign(&mut self, now: u32) -> (Vec<u16>, bool) {
        let (mut codes, mut changed) = (Vec::new(), false);
        while let Some(&c) = self.queue.front() {
            let code = match c {
                '\n' => ENTER,
                '\t' => TAB,
                c if c.is_control() => {
                    self.queue.pop_front();
                    continue;
                }
                c => {
                    let known = self.spare.iter().position(|(s, _)| *s == c);
                    let i = known.or_else(|| {
                        if self.spare.len() < keymap::SPARE.len() {
                            self.spare.push((c, now));
                            changed = true;
                            return Some(self.spare.len() - 1);
                        }
                        let (i, (_, used)) = self.spare.iter().enumerate().min_by_key(|(_, s)| s.1)?;
                        let idle = now.wrapping_sub(*used) >= SETTLE;
                        changed |= idle;
                        idle.then_some(i)
                    });
                    let Some(i) = i else { break };
                    self.spare[i] = (c, now);
                    keymap::SPARE.start + i as u16
                }
            };
            codes.push(code);
            self.queue.pop_front();
        }
        (codes, changed)
    }
}

impl App {
    pub fn set_layout(&mut self, layout: Vec<KeyEntry>) {
        self.typing.layout = layout;
        self.update_keymap();
    }

    fn update_keymap(&mut self) {
        let keyboard = self.seat.get_keyboard().unwrap();
        let mods = keyboard.modifier_state();
        let spare: Vec<char> = self.typing.spare.iter().map(|(c, _)| *c).collect();
        match keyboard.set_keymap_from_string(self, keymap::build(&self.typing.layout, &spare)) {
            // A new keymap starts without Caps Lock and Num Lock.
            Ok(()) if mods.caps_lock || mods.num_lock => {
                keyboard.set_modifier_state(mods);
            }
            Ok(()) => {}
            Err(e) => tracing::warn!("cannot use the keyboard layout: {e}"),
        }
    }

    pub fn type_text(&mut self, text: &str) {
        self.typing.queue.extend(text.replace("\r\n", "\n").replace('\r', "\n").chars());
        if !self.typing.waiting {
            self.type_some();
        }
    }

    fn type_some(&mut self) {
        let (codes, changed) = self.typing.assign(self.now());
        if changed {
            self.update_keymap();
        }
        let keyboard = self.seat.get_keyboard().unwrap();
        for code in codes {
            for state in [KeyState::Pressed, KeyState::Released] {
                let (serial, time) = (SERIAL_COUNTER.next_serial(), self.now());
                let key = (code as u32 + 8).into();
                keyboard.input::<(), _>(self, key, state, serial, time, |_, _, _| FilterResult::Forward);
            }
        }
        self.typing.waiting = !self.typing.queue.is_empty();
        if self.typing.waiting {
            let timer = Timer::from_duration(Duration::from_millis(SETTLE.into()));
            let _ = self.loop_handle.insert_source(timer, |_, _, app| {
                app.type_some();
                TimeoutAction::Drop
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_reused_but_never_twice_at_once() {
        let mut t = Typing::default();
        t.queue.extend("ab\na".chars());
        let first = keymap::SPARE.start;
        assert_eq!(t.assign(0), (vec![first, first + 1, ENTER, first], true));
        t.queue.extend("ba".chars());
        assert_eq!(t.assign(10), (vec![first + 1, first], false));

        let n = keymap::SPARE.len();
        t.queue.extend((0..n as u32 + 5).map(|i| char::from_u32(0x4E00 + i).unwrap()));
        let (mut codes, _) = t.assign(20);
        assert_eq!((codes.len(), t.queue.len()), (n - 2, 7));
        assert_eq!(t.assign(20 + SETTLE - 11), (vec![], false));
        let (more, changed) = t.assign(20 + SETTLE);
        assert_eq!((more.len(), changed, t.queue.len()), (7, true, 0));
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), n - 2);
    }
}
