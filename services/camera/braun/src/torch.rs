//! The rear camera torch: the two flash LEDs exposed by leds_qcom_flash.
//!
//! braun runs in the `video` group, which owns the LED brightness files, so a
//! client can turn the torch on and off through the camera session without
//! needing its own permission.

use std::fs;
use std::io;

/// Brightness used by a plain on/off torch request.
pub const DEFAULT_LEVEL: u8 = 96;

const LEDS: [&str; 2] = [
    "/sys/class/leds/white:flash-0/brightness",
    "/sys/class/leds/white:flash-1/brightness",
];

/// Sets both flash LEDs to `level` (0 is off). If the second LED cannot be
/// written, the first is turned back off.
pub fn set(level: u8) -> io::Result<()> {
    let text = format!("{level}\n");
    fs::write(LEDS[0], &text)?;
    if let Err(error) = fs::write(LEDS[1], &text) {
        let _ = fs::write(LEDS[0], "0\n");
        return Err(error);
    }
    Ok(())
}

/// A torch state owned by one camera session; dropped with the session, it
/// turns the LEDs off.
pub struct Torch {
    level: u8,
}

impl Torch {
    pub fn new() -> Self {
        Self { level: 0 }
    }

    pub fn set(&mut self, level: u8) -> io::Result<()> {
        if level == self.level {
            return Ok(());
        }
        set(level)?;
        self.level = level;
        Ok(())
    }
}

impl Drop for Torch {
    fn drop(&mut self) {
        if self.level != 0 {
            let _ = set(0);
        }
    }
}
