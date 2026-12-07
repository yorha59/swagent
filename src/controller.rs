use crate::{budget, ffi, log, util::*};
use core::{fmt::Write, str::SplitAsciiWhitespace};

const USAGE: Error = Error(
    "usage: controller connect|status|tap BUTTON[+BUTTON...] [MS]|disconnect",
    0,
);

// HidNpadButton bit positions from libnx. Limit the wire interface to the
// buttons needed for controller selection, navigation and the Tesla chord.
fn button_mask(chord: &str) -> Result<u64> {
    let mut mask = 0;
    for button in chord.split('+') {
        let bit = 1
            << match button {
                "A" => 0,
                "B" => 1,
                "RS" => 5,
                "L" => 6,
                "R" => 7,
                "DLEFT" => 12,
                "DUP" => 13,
                "DRIGHT" => 14,
                "DDOWN" => 15,
                _ => return Err(Error("unknown button", 0)),
            };
        if mask & bit != 0 {
            return Err(Error("duplicate button", 0));
        }
        mask |= bit;
    }
    Ok(mask)
}

fn pulse_ms(arg: Option<&str>) -> Result<u64> {
    let Some(arg) = arg else { return Ok(100) };
    if arg.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(ms @ 20..=250) = arg.parse() {
            return Ok(ms);
        }
    }
    Err(Error("duration must be 20..250 ms", 0))
}

// A single instance lives on the command worker. The socket lanes report
// connection loss through the session table and wake the worker for cleanup.
#[derive(Default)]
pub(crate) struct Controller {
    owner: Option<u64>,
}
impl Controller {
    pub(crate) fn reap(&mut self, active: impl Fn(u64) -> bool) {
        if self.owner.is_some_and(|id| !active(id)) {
            self.reset_quiet();
        }
    }

    fn reset(&mut self) -> Result {
        if self.owner.take().is_some() {
            // Cleanup must run even if the command budget has expired.
            let result = unsafe { ffi::sa_pad_close() };
            if result != 0 {
                return Err(Error("clean up HDLS", result));
            }
        }
        Ok(())
    }

    pub(crate) fn reset_quiet(&mut self) {
        if let Err(Error(message, result)) = self.reset() {
            let mut line = Text::<96>::new();
            let _ = write!(line, "controller: error {message} rc={result}");
            log::add(line.str());
        }
    }

    pub(crate) fn command(
        &mut self,
        id: u64,
        mut words: SplitAsciiWhitespace<'_>,
        active: impl Fn() -> bool,
    ) -> Result<&'static [u8]> {
        if crate::is_nro() {
            return Err(Error("HDLS unavailable in NRO mode", 0));
        }
        let check_client = || {
            budget::check()?;
            if active() {
                Ok(())
            } else {
                Err(Error("client disconnected", 0))
            }
        };
        let owned = self.owner == Some(id);
        let busy = self.owner.is_some() && !owned;
        match words.next() {
            Some("status") if words.next().is_none() => Ok(if owned {
                b"controller: connected"
            } else if busy {
                b"controller: busy"
            } else {
                b"controller: disconnected"
            }),
            Some("connect") if words.next().is_none() => {
                if busy {
                    return Err(Error("owned by another client", 0));
                }
                check_client()?;
                if !owned {
                    let result = unsafe { ffi::sa_pad_open() };
                    if result != 0 {
                        return Err(Error("connect HDLS", result));
                    }
                    self.owner = Some(id);
                    let result = rc(unsafe { ffi::sa_pad_set(0) }, "write neutral HDLS state")
                        .and_then(|()| check_client());
                    if result.is_err() {
                        self.reset_quiet();
                        result?;
                    }
                }
                Ok(b"controller: connected")
            }
            Some("disconnect") if words.next().is_none() => {
                if busy {
                    return Err(Error("owned by another client", 0));
                }
                self.reset()?;
                Ok(b"controller: disconnected")
            }
            Some("tap") => {
                let mask = button_mask(words.next().ok_or(USAGE)?)?;
                let duration = pulse_ms(words.next())?;
                if words.next().is_some() {
                    return Err(USAGE);
                }
                if !owned {
                    return Err(Error(
                        if busy {
                            "owned by another client"
                        } else {
                            "connect first"
                        },
                        0,
                    ));
                }
                check_client()?;
                let deadline = now_ms() + duration;
                let pressed = rc(unsafe { ffi::sa_pad_set(mask) }, "write pressed HDLS state");
                let held = pressed.and_then(|()| loop {
                    check_client()?;
                    let remaining = deadline.saturating_sub(now_ms());
                    if remaining == 0 {
                        break Ok(());
                    }
                    sleep(remaining.min(10));
                });
                let neutral = rc(unsafe { ffi::sa_pad_set(0) }, "write neutral HDLS state");
                let result = held.and(neutral);
                if result.is_err() {
                    self.reset_quiet();
                    result?;
                }
                Ok(b"controller: ok")
            }
            _ => Err(USAGE),
        }
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.reset_quiet();
    }
}
