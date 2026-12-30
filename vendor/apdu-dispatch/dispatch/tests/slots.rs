//! Isolation between the slots of the contact interface.

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use apdu_dispatch::{
    app::{App, CommandView, Interface, Result},
    dispatch::{ApduDispatch, ContactSlots, Session},
    interchanges::{Channel, Data, Requester},
};
use heapless::VecView;
use hex_literal::hex;

const SELECT_A: &[u8] = &hex!("00A40400 05 0A01000001");
const SELECT_B: &[u8] = &hex!("00A40400 05 0A01000002");
const VERIFY: &[u8] = &hex!("00200000");
const IS_VERIFIED: &[u8] = &hex!("00CA0000 01");
const LONG: &[u8] = &hex!("00CB0000 10");
const GET_RESPONSE: &[u8] = &hex!("00C00000 10");

/// Remembers a security status until it is deselected.
struct TestApp {
    aid: [u8; 5],
    id: u8,
    verified: bool,
}

impl TestApp {
    fn new(last: u8, id: u8) -> Self {
        Self {
            aid: [0x0A, 1, 0, 0, last],
            id,
            verified: false,
        }
    }
}

impl iso7816::App for TestApp {
    fn aid(&self) -> iso7816::Aid {
        iso7816::Aid::new(&self.aid)
    }
}

impl App for TestApp {
    fn select(&mut self, _: Interface, _: CommandView<'_>, _: &mut VecView<u8>) -> Result {
        Ok(())
    }

    fn deselect(&mut self) {
        self.verified = false;
    }

    fn call(&mut self, _: Interface, apdu: CommandView<'_>, reply: &mut VecView<u8>) -> Result {
        match apdu.instruction().into() {
            0x20u8 => self.verified = true,
            0xCA => reply.push(self.verified as u8).unwrap(),
            _ => reply.resize(40, self.id).unwrap(),
        }
        Ok(())
    }
}

struct Setup {
    dispatch: ApduDispatch<'static>,
    contact: Requester<'static>,
    contactless: Requester<'static>,
    slots: ContactSlots,
    a: TestApp,
    b: TestApp,
    others: [TestApp; 2],
}

impl Setup {
    fn new() -> Self {
        let (contact, contact_rp) = Box::leak(Box::new(Channel::new())).split().unwrap();
        let (contactless, contactless_rp) = Box::leak(Box::new(Channel::new())).split().unwrap();
        let sessions = Box::leak(Box::new([const { Session::new() }; 3]));
        let slots = ContactSlots {
            current: Box::leak(Box::new(AtomicU8::new(0))),
            resets: Box::leak(Box::new(AtomicU32::new(0))),
        };
        Self {
            dispatch: ApduDispatch::new(contact_rp, contactless_rp, sessions)
                .with_contact_slots(slots),
            contact,
            contactless,
            slots,
            a: TestApp::new(1, 0xA0),
            b: TestApp::new(2, 0xB0),
            others: [TestApp::new(1, 0xA1), TestApp::new(1, 0xA2)],
        }
    }

    fn poll(&mut self) {
        let [o1, o2] = &mut self.others;
        self.dispatch
            .poll_slots(&mut [&mut self.a, &mut self.b], &mut [o1, o2]);
    }

    fn send(&mut self, slot: u8, apdu: &[u8]) -> Vec<u8> {
        self.slots.current.store(slot, Ordering::Release);
        self.contact
            .request(Data::from_slice(apdu).unwrap())
            .unwrap();
        self.poll();
        self.contact.take_response().unwrap().to_vec()
    }

    fn send_nfc(&mut self, apdu: &[u8]) -> Vec<u8> {
        self.contactless
            .request(Data::from_slice(apdu).unwrap())
            .unwrap();
        self.poll();
        self.contactless.take_response().unwrap().to_vec()
    }

    fn reset(&mut self, slot: u8) {
        self.slots.resets.fetch_or(1 << slot, Ordering::Release);
    }
}

#[test]
fn security_status_is_per_slot() {
    let mut s = Setup::new();
    for slot in 0..3 {
        assert_eq!(s.send(slot, SELECT_A), hex!("9000"));
    }
    s.send(1, VERIFY);
    assert_eq!(s.send(0, IS_VERIFIED), hex!("00 9000"));
    assert_eq!(s.send(1, IS_VERIFIED), hex!("01 9000"));
    assert_eq!(s.send(2, IS_VERIFIED), hex!("00 9000"));
}

#[test]
fn reset_only_affects_its_slot() {
    let mut s = Setup::new();
    for slot in 0..3 {
        s.send(slot, SELECT_A);
        s.send(slot, VERIFY);
    }
    s.reset(1);
    // The app has to be selected again and lost its security status.
    assert_eq!(s.send(1, IS_VERIFIED), hex!("6A82"));
    s.send(1, SELECT_A);
    assert_eq!(s.send(1, IS_VERIFIED), hex!("00 9000"));
    assert_eq!(s.send(0, IS_VERIFIED), hex!("01 9000"));
    assert_eq!(s.send(2, IS_VERIFIED), hex!("01 9000"));
}

#[test]
fn reset_takes_effect_without_a_request() {
    let mut s = Setup::new();
    s.send(2, SELECT_A);
    s.send(2, VERIFY);
    s.reset(2);
    s.poll();
    assert!(!s.others[1].verified);
}

#[test]
fn chained_responses_can_interleave() {
    let mut s = Setup::new();
    for slot in 0..3 {
        s.send(slot, SELECT_A);
    }
    assert_eq!(s.send(0, LONG), [&[0xA0; 16][..], &hex!("6118")].concat());
    assert_eq!(s.send(1, LONG), [&[0xA1; 16][..], &hex!("6118")].concat());
    assert_eq!(
        s.send(0, GET_RESPONSE),
        [&[0xA0; 16][..], &hex!("6108")].concat()
    );
    assert_eq!(
        s.send(1, GET_RESPONSE),
        [&[0xA1; 16][..], &hex!("6108")].concat()
    );
    assert_eq!(
        s.send(0, GET_RESPONSE),
        [&[0xA0; 8][..], &hex!("9000")].concat()
    );
    assert_eq!(
        s.send(1, GET_RESPONSE),
        [&[0xA1; 8][..], &hex!("9000")].concat()
    );
}

#[test]
fn slots_only_reach_their_own_app() {
    let mut s = Setup::new();
    assert_eq!(s.send(0, SELECT_B), hex!("9000"));
    assert_eq!(s.send(1, SELECT_B), hex!("6A82"));
}

#[test]
fn selecting_another_app_deselects_the_previous_one() {
    let mut s = Setup::new();
    s.send(0, SELECT_A);
    s.send(0, VERIFY);
    s.send(0, SELECT_B);
    assert!(!s.a.verified);
}

#[test]
fn failed_select_keeps_the_current_app() {
    let mut s = Setup::new();
    s.send(0, SELECT_A);
    s.send(0, VERIFY);
    assert_eq!(s.send(0, &hex!("00A40400 05 0A01000009")), hex!("6A82"));
    assert_eq!(s.send(0, IS_VERIFIED), hex!("01 9000"));
}

#[test]
fn contact_reset_waits_for_contactless_transaction() {
    let mut s = Setup::new();
    s.send_nfc(SELECT_A);
    assert_eq!(s.send_nfc(LONG), [&[0xA0; 16][..], &hex!("6118")].concat());
    s.reset(0);
    assert_eq!(
        s.send_nfc(GET_RESPONSE),
        [&[0xA0; 16][..], &hex!("6108")].concat()
    );
    assert_eq!(
        s.send_nfc(GET_RESPONSE),
        [&[0xA0; 8][..], &hex!("9000")].concat()
    );
    assert_eq!(s.send_nfc(LONG), hex!("6A82"));
}
