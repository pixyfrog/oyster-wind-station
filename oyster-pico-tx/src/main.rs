#![no_std]
#![no_main]

use bsp::entry;
use panic_halt as _;
use rp_pico as bsp;

use bsp::hal::{
    clocks::{init_clocks_and_plls, Clock, ClockGate, ClockSource, ClocksManager, StoppableClock},
    fugit::RateExtU32,
    gpio::{FunctionSpi, Pins},
    pac,
    rosc::RingOscillator,
    sio::Sio,
    spi::Spi,
    watchdog::Watchdog,
    xosc::setup_xosc_blocking,
};

use bsp::hal::adc::AdcPin;
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal::spi::SpiBus;
use bsp::hal::fugit::ExtU32;
use bsp::hal::timer::{Alarm, Alarm0, Timer};

use usb_device::{class_prelude::*, prelude::*};
use usbd_serial::{SerialPort, USB_CLASS_CDC};
use core::cell::RefCell;
use portable_atomic:: {AtomicBool, AtomicU32, Ordering};
use bsp::hal::gpio::{FunctionSio, Interrupt, Pin, PullUp, SioInput};
use bsp::hal::gpio::bank0::Gpio22;
use bsp::hal::pac::interrupt;
use critical_section::Mutex;

// ---------------- SX1276 regists we use ---------------
const REG_PA_DAC: u8 = 0x4D;
const PACKET_VERSION: u8 = 0x02;
// true  = bench build: USB serviced. Requires USE_PLL_CLOCK, which is what
//         makes clk_usb 48 MHz so the USB controller can be touched at all.
// false = field build: no USB setup at all. The USB controller is left in
//         reset, because with clk_usb stopped any access to its registers
//         stalls the AHB and hangs the core before the radio is driven.
const DEBUG_USB: bool = false;
// true  = full clock tree (PLL_SYS 125 MHz + PLL_USB 48 MHz).
// false = crystal only, no PLLs — they are the dominant current cost.
const USE_PLL_CLOCK: bool = false;
// true  = send each packet twice ~1 s apart (a single dropped frame then cannot
//         lose the window). false = send once. Off by default: at SF12 the second
//         send costs ~0.28 mA average, ~8-9 days of endurance on the 3500 mAh cell.
const SEND_TWICE: bool = false;
const SUB_SAMPLES_PER_WINDOW: u32 = 200; // shipping cadence: 600 s / 3 s (6 was the bench pair)
const WINDOW_S: u16 = (SUB_SAMPLES_PER_WINDOW * 3) as u16; // 3s per sub_sample
// K: wind run per pulse, in TENTHS of a centimetre — the unit is in the name
// (the old name said centimetres while holding tenths, the two-scale trap).
// This is a GEOMETRIC ESTIMATE, not a calibration: measured radius ~6.5 cm
// (7 cm axis-to-cone-summit; the effective radius is to the cup's centre of
// pressure, ~the midpoint of the cone's depth), assumed anomaly factor 2.5-3
// (2.7 used), 20 pulses per revolution:
//   2*pi * 6.5 cm * 2.7 / 20 = 5.5 cm/pulse  ->  55 tenths.
const K_TENTHS_CM_PER_PULSE: u32 = 55;
const LORA_SF: u8 = 12; // raised to 12 before the mast: insurance for a weak receiver
const LORA_MODEM_CONFIG2: u8 = (LORA_SF << 4 ) | 0x04;  //SF in bit 7..4, paylod CRC on
// Flags byte (packet byte 3).
const FLAG_SENSOR_OK: u8 = 1 << 0;         // bit0: anemometer line read high at least once
const FLAG_BATT_LOW: u8 = 1 << 1;          // bit1: batt_mv below BATT_LOW_MV
const FLAG_WINDOW_TRUNCATED: u8 = 1 << 2;  // bit2: transmitted before a full window
const FLAG_NO_PULSE: u8 = 1 << 3;          // bit3: no pulses drained in this window
// Bits 4..7 are free. They carry why the *previous* boot ended, latched once at
// boot from CHIP_RESET and the watchdog REASON register. The receiver persists
// `flags` verbatim into the spool/archive, so this reaches /readings and /latest
// with no change to the radio, the packet length or the receiver.
const FLAG_RESET_POR: u8 = 1 << 4;         // bit4: last reset was power-on / brown-out
const FLAG_RESET_RUN: u8 = 1 << 5;         // bit5: last reset was the RUN pin
const FLAG_RESET_PSM: u8 = 1 << 6;         // bit6: last reset was a debugger psm_restart
const FLAG_RESET_WDT: u8 = 1 << 7;         // bit7: watchdog logged a reset reason
// The watchdog self-recovers a hung main loop — the failure mode this station has
// actually met (an unbounded wait once hung it permanently) — and reports it: a
// watchdog reset sets WATCHDOG.REASON, which the boot bits above carry into the
// packet. The period must outlast the longest gap between feeds: a 3 s alarm wait
// plus the ~2 s redundant-send close. The HAL caps it at ~8.39 s.
const WDT_PERIOD_US: u32 = 8_000_000;
// An 18650 still has useful capacity at 3.4 V, and a telemetry field on an
// unattended station should warn early rather than report a health signal late.
const BATT_LOW_MV: u16 = 3400;
// VSYS reaches ADC3 (GP29, "voltage_monitor") through an on-board divider.
// Measured on this clone: 1 MOhm / 100 kOhm (~11:1), ~9.02 mV per count.
// Scaled by 1000 to stay integer; recalibrate against a multimeter.
const VSYS_MV_PER_COUNT_X1000: u32 = 9023;
const VSYS_ADC_CHANNEL: u8 = 3; // GP29 / ADC3
// NOTE: the on-board ADC on this clone only comes ready with a 48 MHz clk_adc
// (PLL_USB). The field build has no PLLs, so it does not measure the pack and
// reports "not measured" (batt_mv 0, batt_low 0); the bench build reads it.
const REG_OP_MODE: u8 = 0x01;
const REG_FRF_MSB: u8 = 0x06;
const REG_FRF_MID: u8 = 0x07;
const REG_FRF_LSB: u8 = 0x08;
const REG_PA_CONFIG: u8 = 0x09;
const REG_FIFO_ADDR_PTR: u8 = 0x0D;
const REG_FIFO_TX_BASE: u8 = 0x0E;
const REG_IRQ_FLAGS: u8 = 0x12;
const REG_MODEM_CONFIG1: u8 = 0x1D;
const REG_MODEM_CONFIG2: u8 = 0x1E;
const REG_PREAMBLE_MSB: u8 = 0x20;
const REG_PREAMBLE_LSB: u8 = 0x21;
const REG_PAYLOAD_LENGTH: u8 = 0x22;
const REG_MODEM_CONFIG3: u8 = 0x26;
const REG_SYNC_WORD: u8 = 0x39;

// RegOpMode values: 0x80 = LoRa mode + sleep, then +standby / +TX
const MODE_SLEEP: u8 = 0x80;
const MODE_STANDBY: u8 = 0x81;
const MODE_TX: u8 = 0x83;
const IRQ_TX_DONE: u8 = 0x08;

//The ISR adds to this; the mian loop drais it with swap(0).
static PULSE_COUNT: AtomicU32 = AtomicU32::new(0);

//The pin must be reachable from the ISR to clear the edge, so it lives
// in a critical-section-guarded slot rather than a local Variable.
type AnemometerPin = Pin<Gpio22, FunctionSio<SioInput>, PullUp>;
static ANEMOMETER: Mutex<RefCell<Option<AnemometerPin>>> = Mutex::new(RefCell::new(None));
static ALARM: Mutex<RefCell<Option<Alarm0>>> = Mutex::new(RefCell::new(None));
static ALARM_FIRED: AtomicBool = AtomicBool::new(false);

#[entry]
fn main() -> ! {
    let mut pac = pac::Peripherals::take().unwrap();
    let core = pac::CorePeripherals::take().unwrap();

    // ---- Why did we just boot? (read before anything can clear it) ----
    // CHIP_RESET latches the cause of the last chip reset:
    //   bit 8  had_por          power-on reset OR brown-out detection
    //   bit 16 had_run          reset from the RUN pin (external)
    //   bit 20 had_psm_restart  reset from the debug port
    // It cannot separate power-on from brown-out, and it has no watchdog bit, so
    // also read the watchdog's own REASON (bit0 timer expiry, bit1 forced).
    let chip_reset_bits = pac.VREG_AND_CHIP_RESET.chip_reset().read().bits();
    let watchdog_reason_bits = pac.WATCHDOG.reason().read().bits();
    let reset_flags: u8 = {
        let mut f = 0u8;
        if chip_reset_bits & (1 << 8) != 0 { f |= FLAG_RESET_POR; }
        if chip_reset_bits & (1 << 16) != 0 { f |= FLAG_RESET_RUN; }
        if chip_reset_bits & (1 << 20) != 0 { f |= FLAG_RESET_PSM; }
        if watchdog_reason_bits != 0 { f |= FLAG_RESET_WDT; }
        f
    };

    let mut watchdog = Watchdog::new(pac.WATCHDOG);
    // Bench build: full clock tree, because USB needs PLL_USB at 48 MHz.
    // Field build: crystal only, no PLLs — they are the dominant current cost
    // (PLL_SYS measured ≈ 18 mA, PLL_USB ≈ 3 mA, the crystal ≈ 0.7 mA).
    let mut clocks = if USE_PLL_CLOCK { 
        init_clocks_and_plls(
            rp_pico::XOSC_CRYSTAL_FREQ,
            pac.XOSC,
            pac.CLOCKS,
            pac.PLL_SYS,
            pac.PLL_USB,
            &mut pac.RESETS,
            &mut watchdog,
        )
        .ok()
        .unwrap()
        } else {
            // clk_ref MUST stay on the crystal: the watchdog tick, and so the TIMER's
            // 1 µs tick, derives from it. The ROSC is too imprecise to keep time.
            let xosc = setup_xosc_blocking(pac.XOSC, rp_pico::XOSC_CRYSTAL_FREQ.Hz()).unwrap();
            watchdog.enable_tick_generation((rp_pico::XOSC_CRYSTAL_FREQ / 1_000_000) as u8);
            let mut clocks = ClocksManager::new(pac.CLOCKS);
            clocks.reference_clock.configure_clock(&xosc, xosc.get_freq()).unwrap();
            // clk_ref stays on the crystal at 12 MHz for accurate timing (the watchdog
            // tick and the TIMER's 1 µs tick). clk_sys runs at a quarter of that: the
            // domains that must stay clocked through wfi (sys_io, sys_timer) burn a
            // quarter of the dynamic power, while SPI (~0.75 MHz) and the systick
            // Delay stay valid.
            clocks.system_clock.configure_clock(&xosc, (rp_pico::XOSC_CRYSTAL_FREQ / 4).Hz()).unwrap();
            clocks.peripheral_clock.configure_clock(&clocks.system_clock, clocks.system_clock.freq()).unwrap();

            // Nothing but the crystal may be left running. This mirrors pico-sdk
            // sleep_run_from_dormant_source: stop the USB and ADC clocks, power down
            // both PLLs, and stop the ring oscillator. A BOOTSEL flash can leave the
            // ROM's PLL_USB alive across the jump into the app, and a live PLL costs
            // its full current even when no clock is routed from it. The PLL power
            // register 0x2d is PD | DSMPD | POSTDIVPD | VCOPD from the SDK's pll_deinit.
            clocks.usb_clock.disable();
            clocks.adc_clock.disable();
            pac.PLL_SYS.pwr().write(|w| unsafe { w.bits(0x2d) });
            pac.PLL_USB.pwr().write(|w| unsafe { w.bits(0x2d) });
            RingOscillator::new(pac.ROSC).initialize().disable();
            clocks
        };

    // In the field build, gate every peripheral clock while the core is in wfi,
    // keeping only the two wake sources: the TIMER alarm (sys_timer) and the GP22
    // anemometer edge (sys_io + sys_pads). pico-sdk's sleep_goto_sleep_for keeps
    // only the system timer; we keep IO as well because pulses are counted in wfi.
    // wake_en (all ones) restores every clock on wake, so SPI/radio still work.
    if !DEBUG_USB {
        let mut gate = ClockGate::default();
        gate.set_sys_timer(true);
        gate.set_sys_io(true);
        gate.set_sys_pads(true);
        clocks.configure_sleep_enable(gate);
    }

    // Arm the watchdog now that its tick (clk_ref, on the crystal) is running.
    // Every long wait in this file is bounded and the loop feeds it each pass, so
    // a reset from here means the core genuinely stopped — worth reporting via
    // the boot bits, not hidden.
    watchdog.start(WDT_PERIOD_US.micros());

    let mut delay = cortex_m::delay::Delay::new(core.SYST, clocks.system_clock.freq().to_Hz());

    let sio = Sio::new(pac.SIO);
    let pins = Pins::new(
        pac.IO_BANK0,
        pac.PADS_BANK0,
        sio.gpio_bank0,
        &mut pac.RESETS,
    );

    // ---- SPI0 to the radio (same wiring as the version-check step) ----
    let miso = pins.gpio16.into_function::<FunctionSpi>();
    let sck = pins.gpio18.into_function::<FunctionSpi>();
    let mosi = pins.gpio19.into_function::<FunctionSpi>();

    let spi = Spi::<_, _, _, 8>::new(pac.SPI0, (mosi, miso, sck));
    let mut spi = spi.init(
        &mut pac.RESETS,
        clocks.peripheral_clock.freq(),
        1_000_000u32.Hz(),
        embedded_hal::spi::MODE_0,
    );

    let mut cs = pins.gpio17.into_push_pull_output();
    let mut rst = pins.gpio20.into_push_pull_output();
    // ---- anemometer pulse input ----
    let anemometer = pins.gpio22.into_pull_up_input();
    anemometer.set_interrupt_enabled(Interrupt::EdgeLow, true);
    critical_section::with(|cs| ANEMOMETER.borrow(cs).replace(Some(anemometer)));
    unsafe { pac::NVIC::unmask(pac::Interrupt::IO_IRQ_BANK0) };

    // ---- VSYS battery sense: ADC3 / GP29 ("voltage_monitor") ----
    // Configure the pad. clk_adc is only up in the bench build, so only bring
    // the ADC up there; the field build leaves it down and does not measure.
    let _vsys_pin = AdcPin::new(pins.gpio29).unwrap();
    if USE_PLL_CLOCK {
        let _ = adc_bringup(&pac.RESETS, &pac.ADC);
    }

    let mut timer = Timer::new(pac.TIMER, &mut pac.RESETS, &clocks);
    let mut alarm = timer.alarm_0().unwrap();
    alarm.enable_interrupt();
    critical_section::with(|cs| ALARM.borrow(cs).replace(Some(alarm)));
    unsafe { pac::NVIC::unmask(pac::Interrupt::TIMER_IRQ_0) };
    // ---- USB serial (bench build only) ----
    // Skipping this entirely when DEBUG_USB = false is not just a current saving:
    // the field clock tree never starts PLL_USB, so clk_usb is stopped, and the
    // register/DPRAM writes below would stall the bus and hang the core.
    let usb_bus = if DEBUG_USB {
        Some(UsbBusAllocator::new(bsp::hal::usb::UsbBus::new(
            pac.USBCTRL_REGS,
            pac.USBCTRL_DPRAM,
            clocks.usb_clock,
            true,
            &mut pac.RESETS,
        )))
    } else {
        None
    };
    let mut serial = usb_bus.as_ref().map(SerialPort::new);
    let mut usb_dev = usb_bus.as_ref().map(|bus| {
        UsbDeviceBuilder::new(bus, UsbVidPid(0x16c0, 0x27dd))
            .device_class(USB_CLASS_CDC)
            .build()
    });

    // Bench build: print why we booted. The field build has no USB, so it rides
    // in the free flags bits instead (see reset_flags above).
    if DEBUG_USB {
        if let Some(ser) = serial.as_mut() {
            print_hex32(ser, b"chip_reset=", chip_reset_bits);
            print_hex32(ser, b"wdt_reason=", watchdog_reason_bits);
            print_u16(ser, b"reset_flags=", reset_flags as u16);
        }
    }

    // Reset pulse, then configure the radio for LoRa TX at 868 MHz.
    cs.set_high().unwrap();
    rst.set_low().unwrap();
    delay.delay_ms(1);
    rst.set_high().unwrap();
    delay.delay_ms(10);
    radio_init_tx(&mut spi, &mut cs);
    // Read the modem config back so the bytes on the chip are visible on a USB
    // build; the field build has no serial, so this is inert there.
    if let Some(ser) = serial.as_mut() {
        let c2 = read_register(&mut spi, &mut cs, REG_MODEM_CONFIG2);
        let c3 = read_register(&mut spi, &mut cs, REG_MODEM_CONFIG3);
        print_hex32(ser, b"MODEM_CONFIG2=", c2 as u32);
        print_hex32(ser, b"MODEM_CONFIG3=", c3 as u32);
    }

    let mut sequence: u16 = 0;
    let mut window = Window::new();
    let mut sub_samples: u32 = 0;
    let mut sensor_seen_high = false;
    // No-pulse latch for the window. A single pulse can round wind_avg to 0.0,
    // so this is the only way to tell "genuinely calm" from "sensor silent".
    // Latched from the count already drained by swap(0); no second counter.
    let mut no_pulses_this_window = true;
    loop {
        watchdog.feed();
        if DEBUG_USB {
            if let (Some(dev), Some(ser)) = (usb_dev.as_mut(), serial.as_mut()) {
                dev.poll(&mut [ser]);
            }
        }

        // Measure for 3 seconds, then report.
        critical_section::with (|cs| {
            let mut slot = ALARM.borrow(cs).borrow_mut();
            if let Some(a) = slot.as_mut() {
                a.schedule(3_000_000u32.micros()).unwrap();
            }
        });
        
        while !ALARM_FIRED.load(Ordering::Relaxed) {
            watchdog.feed();
            // Latch "line read high" for the window: a fast wind can leave any
            // single sample low, so sample on every pass and OR the results.
            if anemometer_is_high() {
                sensor_seen_high = true;
            }
            if DEBUG_USB {
                if let (Some(dev), Some(ser)) = (usb_dev.as_mut(), serial.as_mut()) {
                    dev.poll(&mut [ser]);
                }
                delay.delay_ms(1);
            } else {
                cortex_m::asm::wfi();
            }
        }
        ALARM_FIRED.store(false, Ordering::Relaxed);
        let pulses = PULSE_COUNT.swap(0, Ordering::Relaxed);
        if pulses != 0 {
            no_pulses_this_window = false;
        }
        if DEBUG_USB {
            if let Some(ser) = serial.as_mut() {
                print_u16(ser, b"pulses=", pulses as u16);
            }
        }
        
        let speed = speed_cms(pulses, 3000);
        window.push(speed);
        sub_samples += 1;
        if DEBUG_USB {
            if let Some(ser) = serial.as_mut() {
                print_u16(ser, b"speed_cms=", speed as u16);
            }
        }

        if sub_samples >= SUB_SAMPLES_PER_WINDOW {
            let (avg, gust, lull) = window.finish();

            if DEBUG_USB {
                if let Some(ser) = serial.as_mut() {
                    print_u16(ser, b"avg=", avg as u16);
                    print_u16(ser, b"gust=", gust as u16);
                    print_u16(ser, b"lull=", lull as u16);
                    print_u16(ser, b"speed_cms=", speed as u16);
                }
            }

            // VSYS has three states inside the frozen layout:
            //   batt_mv 0, batt_low 0  -> not measured by design (field build)
            //   batt_mv 0, batt_low 1  -> sense fault (a read that should have
            //                             happened, in the bench build, failed)
            //   batt_mv N, batt_low = N < BATT_LOW_MV
            let (battery_mv, batt_low_set) = if USE_PLL_CLOCK {
                let (mv, ok) = sample_vsys(&pac.ADC);
                if ok {
                    (mv, mv < BATT_LOW_MV)
                } else {
                    (0u16, true)
                }
            } else {
                (0u16, false)
            };

            let mut flags = 0u8;
            if sensor_seen_high {
                flags |= FLAG_SENSOR_OK;
            }
            if batt_low_set {
                flags |= FLAG_BATT_LOW;
            }
            if sub_samples < SUB_SAMPLES_PER_WINDOW {
                flags |= FLAG_WINDOW_TRUNCATED;
            }
            if no_pulses_this_window {
                flags |= FLAG_NO_PULSE;
            }
            // Bits 4..7: why the previous boot ended, fixed for this whole run.
            flags |= reset_flags;
            if DEBUG_USB {
                if let Some(ser) = serial.as_mut() {
                    print_u16(ser, b"flags=", flags as u16);
                }
            }

            let packet = build_packet(
                (avg / 10) as u16,
                (gust / 10) as u16,
                (lull / 10) as u16,
                battery_mv,
                sequence,
                flags,
            );
            radio_start_tx(&mut spi, &mut cs, &packet);
            // Wait for TxDone in 10 ms slices. At SF12 an 18-byte packet's airtime is
            // ~1.4 s, so the bound is 2000 ms (200 x 10 ms) — still bounded, because an
            // unbounded wait once hung this station.
            wait_bounded(&mut delay, &mut usb_dev, &mut serial, 2000, 10, || {
                read_register(&mut spi, &mut cs, REG_IRQ_FLAGS) & IRQ_TX_DONE != 0
            });
            radio_tx_finish(&mut spi, &mut cs);

            if DEBUG_USB {
                if let Some(ser) = serial.as_mut() {
                    print_u16(ser, b"TX seq=", sequence);
                }
            }

            // Redundancy: resend the same packet with the same seq ~1 s later, so a
            // single dropped frame does not lose the window. Off by default: at SF12
            // the second send costs ~0.28 mA average — about 8-9 days of endurance on
            // the 3500 mAh cell — which the run judged too expensive. The gap is a
            // bounded, USB-serviced wait, not a blocking delay.
            if SEND_TWICE {
                wait_bounded(&mut delay, &mut usb_dev, &mut serial, 1000, 50, || false);
                radio_start_tx(&mut spi, &mut cs, &packet);
                wait_bounded(&mut delay, &mut usb_dev, &mut serial, 2000, 10, || {
                    read_register(&mut spi, &mut cs, REG_IRQ_FLAGS) & IRQ_TX_DONE != 0
                });
                radio_tx_finish(&mut spi, &mut cs); // radio naps between windows

                if DEBUG_USB {
                    if let Some(ser) = serial.as_mut() {
                        print_u16(ser, b"TX2 seq=", sequence);
                    }
                }
            }
            sequence = sequence.wrapping_add(1);

            window = Window::new();
            sub_samples = 0;
            sensor_seen_high = false;
            no_pulses_this_window = true;
        }
    }
}
#[pac::interrupt]
fn IO_IRQ_BANK0() {
    // Clearl the edge that fired. Miss this and the interrupt re-frires forever.
    critical_section::with(|cs| {
        let mut slot = ANEMOMETER.borrow(cs).borrow_mut();
            if let Some(pin) = slot.as_mut() {
            pin.clear_interrupt(Interrupt::EdgeLow);
        }
    });
    PULSE_COUNT.fetch_add(1, Ordering::Relaxed);
}
#[interrupt]
fn TIMER_IRQ_0() {
    critical_section::with(|cs| {
        let mut slot = ALARM.borrow(cs).borrow_mut();
        if let Some(a) = slot.as_mut() {
            a.clear_interrupt();
        }
    });
    ALARM_FIRED.store(true, Ordering::Relaxed);
}
// ---------------- radio drivers ----------------
// `impl SpiBus<u8>` = "any type that fulfils the SpiBus contract".
// You know traits as shared contracts — this just uses one as a
// parameter type so we don't have to spell out the HAL's long type name.

fn write_register(spi: &mut impl SpiBus<u8>, cs: &mut impl OutputPin, address: u8, value: u8) {
    let mut buf = [address | 0x80, value]; // MSB set = write
    cs.set_low().unwrap();
    let _ = spi.transfer_in_place(&mut buf);
    cs.set_high().unwrap();
}

fn read_register(spi: &mut impl SpiBus<u8>, cs: &mut impl OutputPin, address: u8) -> u8 {
    let mut buf = [address & 0x7F, 0x00]; // MSB clear = read
    cs.set_low().unwrap();
    let _ = spi.transfer_in_place(&mut buf);
    cs.set_high().unwrap();
    buf[1]
}
// The pulse line is pulled up and idles high, so a healthy line reads high
// between pulses. A permanent low means a dead supply or a shorted line.
fn anemometer_is_high() -> bool {
    critical_section::with(|cs| {
        ANEMOMETER
            .borrow(cs)
            .borrow_mut()
            .as_mut()
            .map(|pin| pin.is_high().unwrap_or(false))
            .unwrap_or(false)
    })
}
// Bounded wait that keeps the USB stack serviced. Sleeps in short slices, up to
// `total_ms`, polling USB between them and returning early once `done()` is true.
// The slice count is fixed, so a missed hardware flag can never hang the station.
// Every long-ish wait in this file goes through here, so USB servicing lives in
// one place instead of being scattered.
fn wait_bounded<B, P>(
    delay: &mut cortex_m::delay::Delay,
    usb_dev: &mut Option<UsbDevice<'_, B>>,
    serial: &mut Option<SerialPort<'_, B>>,
    total_ms: u32,
    slice_ms: u32,
    mut done: P,
) where
    B: UsbBus,
    P: FnMut() -> bool,
{
    let mut waited_ms = 0u32;
    while waited_ms < total_ms {
        if DEBUG_USB {
            if let (Some(dev), Some(ser)) = (usb_dev.as_mut(), serial.as_mut()) {
                dev.poll(&mut [ser]);
            }
        }
        delay.delay_ms(slice_ms);
        waited_ms += slice_ms;
        if done() {
            break;
        }
    }
}
// ---- VSYS ADC (bench build only) ----
// The on-board ADC only comes ready with a 48 MHz clk_adc from PLL_USB, which
// the field build does not run. All waits are bounded, so a dead clock can
// never hang the station.

fn adc_bringup(resets: &pac::RESETS, adc: &pac::ADC) -> bool {
    resets.reset().modify(|_, w| w.adc().set_bit());
    cortex_m::asm::delay(16);
    resets.reset().modify(|_, w| w.adc().clear_bit());
    let mut spins = 100_000u32;
    while !resets.reset_done().read().adc().bit_is_set() {
        if spins == 0 {
            return false;
        }
        spins -= 1;
    }
    adc.cs().modify(|_, w| w.en().set_bit());
    let mut spins = 100_000u32;
    while !adc.cs().read().ready().bit_is_set() {
        if spins == 0 {
            return false;
        }
        spins -= 1;
    }
    true
}

fn read_vsys_raw(adc: &pac::ADC) -> Option<u16> {
    let mut spins = 100_000u32;
    while !adc.cs().read().ready().bit_is_set() {
        if spins == 0 {
            return None;
        }
        spins -= 1;
    }
    adc.cs().modify(|_, w| unsafe {
        w.ainsel().bits(VSYS_ADC_CHANNEL).start_once().set_bit()
    });
    let mut spins = 100_000u32;
    while !adc.cs().read().ready().bit_is_set() {
        if spins == 0 {
            return None;
        }
        spins -= 1;
    }
    Some(adc.result().read().result().bits())
}

// Discard the first conversion, average the next eight, convert to mV.
fn sample_vsys(adc: &pac::ADC) -> (u16, bool) {
    let _ = read_vsys_raw(adc);
    let mut sum = 0u32;
    let mut n = 0u32;
    for _ in 0..8 {
        if let Some(r) = read_vsys_raw(adc) {
            sum += r as u32;
            n += 1;
        }
    }
    if n == 0 {
        return (0, false);
    }
    let raw = (sum / n) as u16;
    if raw == 0 || raw >= 4095 {
        return (0, false);
    }
    (((raw as u32 * VSYS_MV_PER_COUNT_X1000) / 1000) as u16, true)
}
fn speed_cms(pulses: u32, window_ms: u32) -> u32 {
    let window_s = window_ms / 1000;
    if window_s == 0 {
        return 0;
    }
    (pulses * K_TENTHS_CM_PER_PULSE) / (window_s * 10)
}
//One measurement window, hold the numbers has subsample arrives
struct Window {
    sum_cms: u32,
    sample: u32 ,
    gust_cms: Option<u32>,
    lull_cms: Option<u32>,
}

impl Window {
    fn new() -> Self {
        Window {
        sum_cms : 0,
        sample : 0,
        gust_cms : None,
        lull_cms : None,
    }
    }
    fn push(&mut self, speed_cms: u32) {
        self.sum_cms += speed_cms;
        self.sample += 1;

        if self.gust_cms.is_none() || speed_cms > self.gust_cms.unwrap() {
            self.gust_cms = Some(speed_cms);
        }
        if self.lull_cms.is_none() || speed_cms < self.lull_cms.unwrap() {
            self.lull_cms = Some(speed_cms);
        }
    } 

    // return average, gust, lull, all in cms 
    fn finish(&self) -> (u32, u32, u32) {
        (
            if self.sample == 0 {0} else {self.sum_cms/self.sample},
            self.gust_cms.unwrap_or(0),
            self.lull_cms.unwrap_or(0),
            )
    }
}

// Burst write to the FIFO: CS stays low across address byte + all data bytes.
fn write_fifo(spi: &mut impl SpiBus<u8>, cs: &mut impl OutputPin, data: &[u8]) {
    cs.set_low().unwrap();
    let _ = spi.write(&[0x80]); // register 0x00 (FIFO), write mode
    let _ = spi.write(data);
    cs.set_high().unwrap();
}

fn radio_init_tx(spi: &mut impl SpiBus<u8>, cs: &mut impl OutputPin) {
    write_register(spi, cs, REG_OP_MODE, MODE_SLEEP); // LoRa mode can only be set in sleep
    // 868 MHz: frf = 868e6 * 2^19 / 32e6 = 0xD90000 (same math as the Orange Pi)
    write_register(spi, cs, REG_FRF_MSB, 0xD9);
    write_register(spi, cs, REG_FRF_MID, 0x00);
    write_register(spi, cs, REG_FRF_LSB, 0x00);

    write_register(spi, cs, REG_MODEM_CONFIG1, 0x72); // BW 125 kHz, CR 4/5, explicit header
    write_register(spi, cs, REG_MODEM_CONFIG2, LORA_MODEM_CONFIG2); // SF12, payload CRC on
    write_register(spi, cs, REG_MODEM_CONFIG3, 0x0C); // AGC auto + LowDataRateOptimize (SF11/12 at BW125)
    write_register(spi, cs, REG_PREAMBLE_MSB, 0x00);
    write_register(spi, cs, REG_PREAMBLE_LSB, 0x08);  // preamble = 8 symbols
    write_register(spi, cs, REG_SYNC_WORD, 0x12);
    write_register(spi, cs, REG_FIFO_TX_BASE, 0x00);
    write_register(spi, cs, REG_PA_DAC, 0x87); // enable teh +20 dBfm PAG_BOOST mode
    write_register(spi, cs, REG_PA_CONFIG, 0xFF);  // PA_BOOST, ceiling 7, trim 15
    // Rest in SLEEP, not STANDBY: between init and the first radio_send (one whole
    // measurement window) the module would otherwise idle in standby at ~1.5 mA.
    write_register(spi, cs, REG_OP_MODE, MODE_SLEEP);
}

// Start a transmit: load the FIFO and enter TX, then return immediately so the
// caller can keep servicing USB while the radio works. radio_tx_finish() ends it.
fn radio_start_tx(
    spi: &mut impl SpiBus<u8>,
    cs: &mut impl OutputPin,
    payload: &[u8],
) {
    write_register(spi, cs, REG_OP_MODE, MODE_STANDBY);
    write_register(spi, cs, REG_FIFO_ADDR_PTR, 0x00); // write at TX base address
    write_register(spi, cs, REG_PAYLOAD_LENGTH, payload.len() as u8);
    write_fifo(spi, cs, payload);
    write_register(spi, cs, REG_OP_MODE, MODE_TX);  
}

// End a transmit: clear the IRQ flags and return the radio to sleep.
fn radio_tx_finish(spi: &mut impl SpiBus<u8>, cs: &mut impl OutputPin) {
    write_register(spi, cs, REG_IRQ_FLAGS, 0xFF);     // clear all IRQ flags
    write_register(spi, cs, REG_OP_MODE, MODE_SLEEP); // radio naps between packets
}

// ---------------- packet (same format as packet.rs) ----------------

fn crc8_sum(data: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for b in data {
        crc = crc.wrapping_add(*b);
    }
    crc
}
fn build_packet(
    avg_01: u16,
    gust_01: u16,
    lull_01: u16,
    battery_mv: u16,
    sequence: u16,
    flags: u8,
    ) -> [u8; 18]{
    let mut p = [0u8; 18];
    p[0] = 0xAA;            // magic
    p[1] = PACKET_VERSION;  // 0x02
    p[2] = 1;               // node id
    p[3] = flags;           // bit0 sensor_ok, bit1 batt_low, bit2 window_truncated, bit3 no_pulse
    p[4] = (avg_01 >> 8) as u8; // wind_avg, big-endian
    p[5] = (avg_01 & 0xFF) as u8;
    p[6] = (gust_01 >> 8) as u8;
    p[7] = (gust_01 & 0xFF) as u8;
    p[8] = (lull_01 >> 8) as u8;
    p[9] = (lull_01 & 0xFF) as u8;
    p[10] = (battery_mv >> 8) as u8;
    p[11] = (battery_mv & 0xFF) as u8;
    p[12] = (sequence >> 8) as u8;
    p[13] = (sequence & 0xFF) as u8;
    p[14] = (WINDOW_S >> 8) as u8;
    p[15] = (WINDOW_S & 0xFF) as u8;
    p[16] = SUB_SAMPLES_PER_WINDOW as u8;
    p[17] = crc8_sum(&p[0..17]);
    p
}


// ---------------- serial printing helpers ----------------

fn write_all(serial: &mut SerialPort<'_, bsp::hal::usb::UsbBus>, mut data: &[u8]) {
    while !data.is_empty() {
        match serial.write(data) {
            Ok(n) if n > 0 => data = &data[n..],
            _ => break,
        }
    }
}

// Decimal print without any formatting library: peel digits off the end
// (v % 10) into a small array, then send the filled slice.
fn print_u16(serial: &mut SerialPort<'_, bsp::hal::usb::UsbBus>, label: &[u8], mut v: u16) {
    let mut digits = [b'0'; 5];
    let mut i = 5;
    if v == 0 {
        i = 4;
    }
    while v > 0 {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    write_all(serial, label);
    write_all(serial, &digits[i..]);
    write_all(serial, b"\r\n");
}

// Fixed-width hex, because the reset-cause bits sit at 8/16/20/24 and a decimal
// print would hide which bit is set.
fn print_hex32(serial: &mut SerialPort<'_, bsp::hal::usb::UsbBus>, label: &[u8], v: u32) {
    let mut buf = [b'0'; 8];
    for i in 0..8 {
        let nibble = ((v >> (i * 4)) & 0xF) as u8;
        buf[7 - i] = if nibble < 10 { b'0' + nibble } else { b'a' + (nibble - 10) };
    }
    write_all(serial, label);
    write_all(serial, b"0x");
    write_all(serial, &buf);
    write_all(serial, b"\r\n");
}
