//! April Brother USB dongle (nRF52840) pin definitions.
//!
//! Pinout, from the LOGITacker board header:
//!   LED1   = P0.06   (active-low)
//!   Button = P1.06   (active-low, internal pull-up; behind the small hole)
//!
//! Holding the button while plugging in starts the UF2 bootloader.

use embedded_hal::digital::v2::{InputPin, OutputPin};
use nrf52840_hal::gpio::{p0, p1, Input, Level, Output, Pin, PullUp, PushPull};
use nrf52840_pac::{P0, P1};

pub struct Leds {
    led: Pin<Output<PushPull>>,
}

impl Leds {
    pub fn set_brightness(&mut self, b: u8) {
        let _ = if b >= 128 {
            self.led.set_low()
        } else {
            self.led.set_high()
        };
    }
}

pub struct Buttons {
    button: Pin<Input<PullUp>>,
}

impl Buttons {
    pub fn left(&self) -> bool {
        self.button.is_low().unwrap_or(false)
    }
    pub fn right(&self) -> bool {
        false
    }
    /// A single button cannot deny; the request times out instead.
    pub fn explicit_deny(&self) -> bool {
        false
    }
}

pub fn init(p0_periph: P0, p1_periph: P1) -> (Leds, Buttons) {
    let p0 = p0::Parts::new(p0_periph);
    let p1 = p1::Parts::new(p1_periph);

    let mut leds = Leds {
        led: p0.p0_06.into_push_pull_output(Level::High).degrade(),
    };

    // Boot indication: 3 quick LED blinks (sync).
    const BLINK_CYCLES: u32 = 64_000_000 / 5 / 4;
    for _ in 0..3 {
        leds.set_brightness(255);
        cortex_m::asm::delay(BLINK_CYCLES);
        leds.set_brightness(0);
        cortex_m::asm::delay(BLINK_CYCLES);
    }

    let button = p1.p1_06.into_pullup_input().degrade();
    (leds, Buttons { button })
}
