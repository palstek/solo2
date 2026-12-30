//! The CCID class of the firmware on a simulated USB bus.
//!
//! The host side is a Unix socket that `libusb-shim.c` connects to. Every connection
//! carries one transfer at a time:
//!
//! - request: operation, endpoint (`u8` each), timeout in ms, length (`u32` LE each), data
//! - reply: status (`i32` LE, a libusb error code), length (`u32` LE), data

use std::{
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use usb_device::{
    bus::{PollResult, UsbBus, UsbBusAllocator},
    class_prelude::EndpointAddress,
    device::{UsbDeviceBuilder, UsbDeviceState, UsbVidPid},
    endpoint::EndpointType,
    Result, UsbDirection, UsbError,
};
use usbd_ccid::{Ccid, Slots, Status};

const PACKET_SIZE: usize = 64;
const ENDPOINTS: usize = 2;

const OP_CONTROL: u8 = 0;
const OP_BULK_OUT: u8 = 1;
const OP_BULK_IN: u8 = 2;

const LIBUSB_ERROR_INVALID_PARAM: i32 = -2;
const LIBUSB_ERROR_TIMEOUT: i32 = -7;
const LIBUSB_ERROR_PIPE: i32 = -9;

#[derive(Default)]
struct Endpoint {
    /// Packet from the host; the endpoint NAKs until the device has read it.
    out: Option<Vec<u8>>,
    setup: bool,
    /// Packet for the host; the device cannot write until the host has read it.
    in_: Option<Vec<u8>>,
    in_complete: bool,
    stalled: [bool; 2],
}

#[derive(Default)]
struct Wires {
    endpoints: [Endpoint; ENDPOINTS],
    reset: bool,
}

#[derive(Clone, Default)]
pub struct Bus {
    wires: Arc<(Mutex<Wires>, Condvar)>,
    allocated: [usize; 2],
}

impl Bus {
    fn lock(&self) -> MutexGuard<'_, Wires> {
        self.wires.0.lock().unwrap()
    }

    fn notify(&self) {
        self.wires.1.notify_all();
    }

    /// Wait until `f` returns a value.
    fn wait<T>(
        &self,
        deadline: Option<Instant>,
        mut f: impl FnMut(&mut Wires) -> Option<T>,
    ) -> std::result::Result<T, i32> {
        let mut wires = self.lock();
        loop {
            if let Some(value) = f(&mut wires) {
                self.notify();
                return Ok(value);
            }
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::from_secs(1),
            };
            if left.is_zero() {
                return Err(LIBUSB_ERROR_TIMEOUT);
            }
            wires = self.wires.1.wait_timeout(wires, left).unwrap().0;
        }
    }

    fn host_out(&self, ep: usize, packet: &[u8], setup: bool, deadline: Option<Instant>) -> i32 {
        self.wait(deadline, |wires| {
            let ep = &mut wires.endpoints[ep];
            if ep.stalled[UsbDirection::Out as usize >> 7] && !setup {
                return Some(LIBUSB_ERROR_PIPE);
            }
            if ep.out.is_some() {
                return None;
            }
            ep.out = Some(packet.into());
            ep.setup = setup;
            Some(0)
        })
        .unwrap_or_else(|error| error)
    }

    /// Read until a short packet or until `len` bytes are there.
    fn host_in(
        &self,
        ep: usize,
        len: usize,
        deadline: Option<Instant>,
    ) -> std::result::Result<Vec<u8>, i32> {
        let mut data = Vec::new();
        loop {
            let packet = self.wait(deadline, |wires| {
                let ep = &mut wires.endpoints[ep];
                if ep.stalled[UsbDirection::In as usize >> 7] {
                    return Some(Err(LIBUSB_ERROR_PIPE));
                }
                let packet = ep.in_.take()?;
                ep.in_complete = true;
                Some(Ok(packet))
            })??;
            data.extend_from_slice(&packet);
            if packet.len() < PACKET_SIZE || data.len() >= len {
                return Ok(data);
            }
        }
    }

    /// Control transfer without an OUT data stage.
    fn host_control(
        &self,
        setup: &[u8],
        deadline: Option<Instant>,
    ) -> std::result::Result<Vec<u8>, i32> {
        if setup.len() != 8 {
            return Err(LIBUSB_ERROR_INVALID_PARAM);
        }
        {
            let ep = &mut self.lock().endpoints[0];
            ep.stalled = [false; 2];
            ep.in_ = None;
        }
        let ok = |status| if status == 0 { Ok(()) } else { Err(status) };
        ok(self.host_out(0, setup, true, deadline))?;
        let len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        let data = self.host_in(0, len, deadline)?;
        if setup[0] & 0x80 != 0 {
            ok(self.host_out(0, &[], false, deadline))?;
        }
        Ok(data)
    }
}

impl UsbBus for Bus {
    fn alloc_ep(
        &mut self,
        dir: UsbDirection,
        addr: Option<EndpointAddress>,
        _: EndpointType,
        max_packet_size: u16,
        _: u8,
    ) -> Result<EndpointAddress> {
        assert_eq!(max_packet_size as usize, PACKET_SIZE);
        if let Some(addr) = addr {
            return Ok(addr);
        }
        let used = &mut self.allocated[dir as usize >> 7];
        *used += 1;
        if *used >= ENDPOINTS {
            return Err(UsbError::EndpointOverflow);
        }
        Ok(EndpointAddress::from_parts(*used, dir))
    }

    fn enable(&mut self) {}

    fn reset(&self) {
        self.lock().endpoints = Default::default();
        self.notify();
    }

    fn set_device_address(&self, _: u8) {}

    fn write(&self, addr: EndpointAddress, buf: &[u8]) -> Result<usize> {
        assert!(buf.len() <= PACKET_SIZE);
        let ep = &mut self.lock().endpoints[addr.index()];
        if ep.in_.is_some() {
            return Err(UsbError::WouldBlock);
        }
        ep.in_ = Some(buf.into());
        self.notify();
        Ok(buf.len())
    }

    fn read(&self, addr: EndpointAddress, buf: &mut [u8]) -> Result<usize> {
        let ep = &mut self.lock().endpoints[addr.index()];
        let packet = ep.out.take().ok_or(UsbError::WouldBlock)?;
        ep.setup = false;
        buf[..packet.len()].copy_from_slice(&packet);
        self.notify();
        Ok(packet.len())
    }

    fn set_stalled(&self, addr: EndpointAddress, stalled: bool) {
        self.lock().endpoints[addr.index()].stalled[addr.direction() as usize >> 7] = stalled;
        self.notify();
    }

    fn is_stalled(&self, addr: EndpointAddress) -> bool {
        self.lock().endpoints[addr.index()].stalled[addr.direction() as usize >> 7]
    }

    fn suspend(&self) {}

    fn resume(&self) {}

    fn poll(&self) -> PollResult {
        let mut wires = self.lock();
        if std::mem::take(&mut wires.reset) {
            return PollResult::Reset;
        }
        let (mut ep_out, mut ep_in_complete, mut ep_setup) = (0, 0, 0);
        for (i, ep) in wires.endpoints.iter_mut().enumerate() {
            ep_setup |= u16::from(ep.out.is_some() && ep.setup) << i;
            ep_out |= u16::from(ep.out.is_some() && !ep.setup) << i;
            ep_in_complete |= u16::from(std::mem::take(&mut ep.in_complete)) << i;
        }
        if ep_out | ep_in_complete | ep_setup == 0 {
            return PollResult::None;
        }
        PollResult::Data {
            ep_out,
            ep_in_complete,
            ep_setup,
        }
    }
}

fn serve(mut stream: UnixStream, bus: &Bus) -> io::Result<()> {
    loop {
        let mut header = [0; 10];
        stream.read_exact(&mut header)?;
        let field = |i: usize| u32::from_le_bytes(header[i..][..4].try_into().unwrap());
        let (op, timeout, len) = (header[0], field(2), field(6) as usize);
        let deadline =
            (timeout != 0).then(|| Instant::now() + Duration::from_millis(timeout.into()));
        // A bulk IN request has no data; its length is the size of the host's buffer.
        let mut data = vec![0; if op == OP_BULK_IN { 0 } else { len }];
        stream.read_exact(&mut data)?;

        let result = match op {
            OP_CONTROL => bus.host_control(&data, deadline),
            OP_BULK_OUT => data
                .chunks(PACKET_SIZE)
                .map(|packet| bus.host_out(1, packet, false, deadline))
                .find(|status| *status != 0)
                .map_or(Ok(Vec::new()), Err),
            OP_BULK_IN => bus.host_in(1, len, deadline),
            _ => Err(LIBUSB_ERROR_INVALID_PARAM),
        };
        let (status, data) = match result {
            Ok(data) => (0, data),
            Err(status) => (status, Vec::new()),
        };
        let mut reply = status.to_le_bytes().to_vec();
        reply.extend_from_slice(&(data.len() as u32).to_le_bytes());
        reply.extend_from_slice(&data);
        stream.write_all(&reply)?;
    }
}

/// Run the USB device. Like the interrupt handler of the firmware, this never waits for
/// the thread that processes the APDUs.
pub fn run<const N: usize>(
    bus: Bus,
    socket: &Path,
    requester: interchange::Requester<'static, heapless::Vec<u8, N>, heapless::Vec<u8, N>>,
    slots: Slots,
) {
    let allocator = UsbBusAllocator::new(bus.clone());
    let mut ccid = Ccid::with_slots(&allocator, requester, Some(b"Solo 2"), slots);
    let mut device = UsbDeviceBuilder::new(&allocator, UsbVidPid(0x1209, 0xBEEE))
        .manufacturer("SoloKeys")
        .product("Solo 2 Multicard Simulator")
        .serial_number("SIMULATOR")
        .device_release(0x0100)
        .max_packet_size_0(PACKET_SIZE as u8)
        .build();

    // Plugging in: bus reset and SET_CONFIGURATION, which the host kernel does.
    bus.lock().reset = true;
    device.poll(&mut [&mut ccid]);
    let host = bus.clone();
    let plugged = thread::spawn(move || host.host_control(&[0, 9, 1, 0, 0, 0, 0, 0], None));
    let socket = socket.to_owned();
    let mut listening = false;

    let mut wait_extension: Option<Instant> = None;
    loop {
        {
            let wires = bus.lock();
            let pending = wires
                .endpoints
                .iter()
                .any(|ep| ep.out.is_some() || ep.in_complete);
            if !pending {
                // Responses of the cards arrive without a notification.
                drop(bus.wires.1.wait_timeout(wires, Duration::from_micros(500)));
            }
        }
        ccid.check_for_app_response();
        device.poll(&mut [&mut ccid]);

        let mut status = ccid.did_start_processing();
        if wait_extension.is_some_and(|at| at <= Instant::now()) {
            wait_extension = None;
            if matches!(status, Status::Idle) {
                status = ccid.send_wait_extension();
            }
        }
        if let Status::ReceivedData(delay) = status {
            wait_extension = Some(Instant::now() + Duration::from_millis(delay.0.into()));
        }

        if !listening && plugged.is_finished() && device.state() == UsbDeviceState::Configured {
            listening = true;
            std::fs::remove_file(&socket).ok();
            let listener = UnixListener::bind(&socket).expect("failed to bind socket");
            let host = bus.clone();
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let host = host.clone();
                    thread::spawn(move || serve(stream, &host));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicU8, Ordering::SeqCst};

    type Data = heapless::Vec<u8, 3072>;

    const POWER_ON: u8 = 0x62;
    const POWER_OFF: u8 = 0x63;
    const GET_SLOT_STATUS: u8 = 0x65;
    const GET_PARAMETERS: u8 = 0x6C;
    const XFR_BLOCK: u8 = 0x6F;
    const DATA_BLOCK: u8 = 0x80;
    const SLOT_STATUS: u8 = 0x81;
    const PARAMETERS: u8 = 0x82;

    const FAILED: u8 = 0x40;
    const NO_ICC: u8 = 0x02;
    const TIME_EXTENSION: u8 = 0x80;
    const BAD_SLOT: u8 = 0x05;
    const SLOT_BUSY: u8 = 0xE0;

    struct Reader {
        bus: Bus,
        cards: interchange::Responder<'static, Data, Data>,
        current: &'static AtomicU8,
        resets: &'static AtomicU32,
    }

    #[derive(Debug, PartialEq)]
    struct Reply {
        kind: u8,
        slot: u8,
        seq: u8,
        status: u8,
        error: u8,
        chain: u8,
        data: Vec<u8>,
    }

    impl Reader {
        fn new(name: &str) -> Self {
            let channel = Box::leak(Box::new(interchange::Channel::<Data, Data>::new()));
            let (requester, cards) = channel.split().unwrap();
            let current: &AtomicU8 = Box::leak(Box::default());
            let resets: &AtomicU32 = Box::leak(Box::default());
            let slots = Slots {
                count: 6,
                current,
                resets,
            };
            let bus = Bus::default();
            let device = bus.clone();
            let socket = std::env::temp_dir().join(format!("{}-{name}.sock", std::process::id()));
            let path = socket.clone();
            thread::spawn(move || run(device, &path, requester, slots));
            while !socket.exists() {
                thread::sleep(Duration::from_millis(1));
            }
            std::fs::remove_file(socket).unwrap();
            resets.store(0, SeqCst);
            Self {
                bus,
                cards,
                current,
                resets,
            }
        }

        fn deadline() -> Option<Instant> {
            Some(Instant::now() + Duration::from_secs(3))
        }

        fn send(&self, kind: u8, slot: u8, seq: u8, param: u8, data: &[u8]) {
            let mut message = vec![kind];
            message.extend_from_slice(&(data.len() as u32).to_le_bytes());
            message.extend_from_slice(&[slot, seq, 0, param, 0]);
            message.extend_from_slice(data);
            for packet in message.chunks(PACKET_SIZE) {
                assert_eq!(self.bus.host_out(1, packet, false, Self::deadline()), 0);
            }
        }

        /// Empty block that asks for the next part of a chained reply.
        fn send_continue(&self, slot: u8, seq: u8) {
            let packet = [XFR_BLOCK, 0, 0, 0, 0, slot, seq, 0, 0x10, 0];
            assert_eq!(self.bus.host_out(1, &packet, false, Self::deadline()), 0);
        }

        fn receive(&self) -> Reply {
            let raw = self.bus.host_in(1, 4096, Self::deadline()).unwrap();
            assert_eq!(raw[1..5], (raw.len() as u32 - 10).to_le_bytes());
            Reply {
                kind: raw[0],
                slot: raw[5],
                seq: raw[6],
                status: raw[7],
                error: raw[8],
                chain: raw[9],
                data: raw[10..].into(),
            }
        }

        fn command(&self, kind: u8, slot: u8, seq: u8) -> Reply {
            self.send(kind, slot, seq, 0, &[]);
            self.receive()
        }

        fn take_request(&mut self) -> Vec<u8> {
            let end = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(request) = self.cards.take_request() {
                    return request.to_vec();
                }
                assert!(Instant::now() < end, "no request");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn respond(&mut self, data: &[u8]) {
            self.cards.respond(data.try_into().unwrap()).unwrap();
        }
    }

    fn reply(kind: u8, slot: u8, seq: u8, status: u8, error: u8, data: &[u8]) -> Reply {
        Reply {
            kind,
            slot,
            seq,
            status,
            error,
            chain: 0,
            data: data.into(),
        }
    }

    #[test]
    fn descriptor_announces_all_slots() {
        let reader = Reader::new("descriptor");
        let config = reader
            .bus
            .host_control(&[0x80, 6, 0, 2, 0, 0, 0, 2], Reader::deadline())
            .unwrap();
        let ccid = &config[18..];
        assert_eq!(ccid[..2], [54, 0x21]);
        assert_eq!(ccid[4], 5, "bMaxSlotIndex");
        assert_eq!(ccid[53], 1, "bMaxCCIDBusySlots");
    }

    #[test]
    fn replies_carry_the_slot() {
        let mut reader = Reader::new("slots");
        for slot in 0..6 {
            let seq = 10 + slot;
            let atr = reader.command(POWER_ON, slot, seq);
            assert_eq!((atr.kind, atr.slot, atr.seq), (DATA_BLOCK, slot, seq));
            assert_eq!(atr.data[0], 0x3B);
            let status = reader.command(GET_SLOT_STATUS, slot, seq);
            assert_eq!(status, reply(SLOT_STATUS, slot, seq, 0, 0, &[]));
            let parameters = reader.command(GET_PARAMETERS, slot, seq);
            assert_eq!(
                (parameters.kind, parameters.slot, parameters.seq),
                (PARAMETERS, slot, seq)
            );

            reader.send(XFR_BLOCK, slot, seq, 0, &[slot; 5]);
            assert_eq!(reader.take_request(), [slot; 5]);
            assert_eq!(reader.current.load(SeqCst), slot);
            reader.respond(&[0x90, slot]);
            assert_eq!(
                reader.receive(),
                reply(DATA_BLOCK, slot, seq, 0, 0, &[0x90, slot])
            );
        }
    }

    #[test]
    fn power_commands_reset_one_card() {
        let reader = Reader::new("power");
        reader.command(GET_SLOT_STATUS, 2, 1);
        assert_eq!(reader.resets.swap(0, SeqCst), 0);
        reader.command(POWER_OFF, 2, 2);
        assert_eq!(reader.resets.swap(0, SeqCst), 1 << 2);
        reader.command(POWER_ON, 5, 3);
        assert_eq!(reader.resets.swap(0, SeqCst), 1 << 5);
    }

    #[test]
    fn missing_slot_is_rejected() {
        let mut reader = Reader::new("missing");
        for slot in [6, 0xFF] {
            for kind in [GET_SLOT_STATUS, POWER_ON, XFR_BLOCK] {
                let status = reader.command(kind, slot, 7);
                assert_eq!(
                    status,
                    reply(SLOT_STATUS, slot, 7, FAILED | NO_ICC, BAD_SLOT, &[])
                );
            }
        }
        assert_eq!(reader.resets.load(SeqCst), 0);
        assert!(reader.cards.take_request().is_none());
    }

    #[test]
    fn busy_reader_keeps_the_transaction() {
        let mut reader = Reader::new("busy");
        reader.send(XFR_BLOCK, 3, 1, 0, &[1, 2, 3, 4]);
        assert_eq!(reader.take_request(), [1, 2, 3, 4]);

        reader.send(XFR_BLOCK, 4, 2, 0, &[5, 6, 7, 8]);
        assert_eq!(
            reader.receive(),
            reply(SLOT_STATUS, 4, 2, FAILED, SLOT_BUSY, &[])
        );
        let status = reader.command(GET_SLOT_STATUS, 4, 3);
        assert_eq!(status, reply(SLOT_STATUS, 4, 3, 0, 0, &[]));
        assert_eq!(reader.current.load(SeqCst), 3);

        // The reply spans two blocks; the other slot has to wait for both.
        let data: Vec<u8> = (0..100).collect();
        reader.respond(&data);
        let first = reader.receive();
        assert_eq!((first.slot, first.seq, first.chain), (3, 1, 1));
        reader.send(XFR_BLOCK, 4, 4, 0, &[5, 6, 7, 8]);
        assert_eq!(
            reader.receive(),
            reply(SLOT_STATUS, 4, 4, FAILED, SLOT_BUSY, &[])
        );
        reader.send_continue(3, 5);
        let second = reader.receive();
        assert_eq!((second.slot, second.seq, second.chain), (3, 5, 2));
        assert_eq!([first.data, second.data].concat(), data);

        reader.send(XFR_BLOCK, 4, 6, 0, &[5, 6, 7, 8]);
        assert_eq!(reader.take_request(), [5, 6, 7, 8]);
        assert_eq!(reader.current.load(SeqCst), 4);
    }

    #[test]
    fn long_command_and_time_extension() {
        let mut reader = Reader::new("long");
        let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
        reader.send(XFR_BLOCK, 5, 9, 0, &data);
        assert_eq!(reader.take_request(), data);
        assert_eq!(
            reader.receive(),
            reply(DATA_BLOCK, 5, 9, TIME_EXTENSION, 1, &[])
        );
        reader.respond(&[0x90, 0]);
        assert_eq!(reader.receive(), reply(DATA_BLOCK, 5, 9, 0, 0, &[0x90, 0]));
    }

    #[test]
    fn bus_reset_resets_all_cards() {
        let reader = Reader::new("bus-reset");
        reader.bus.lock().reset = true;
        let end = Instant::now() + Duration::from_secs(3);
        while reader.resets.load(SeqCst) != 0b11_1111 {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
        let status = reader.command(GET_SLOT_STATUS, 1, 1);
        assert_eq!(status, reply(SLOT_STATUS, 1, 1, 0, 0, &[]));
    }
}
