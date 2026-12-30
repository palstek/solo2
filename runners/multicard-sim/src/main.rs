//! Several OpenPGP cards sharing one trussed service, each in its own reader slot.
//!
//! The APDU path is the one of the firmware: `usbd-ccid` on a simulated USB bus and
//! `apdu-dispatch`, connected by one interchange.
//!
//! FOR TESTING ONLY: trussed's `virt` platform seeds its RNG with a constant, so
//! every key generated here is predictable.

mod usb;

use std::{
    path::PathBuf,
    sync::atomic::{AtomicU32, AtomicU8},
    thread,
    time::{Duration, Instant},
};

use apdu_dispatch::{
    dispatch::{ApduDispatch, ContactSlots, Session},
    interchanges::Channel,
    App,
};
use clap::{Parser, ValueEnum};
use opcard::{
    virt::dispatch::{Dispatch, BACKENDS},
    Card, Options,
};
use trussed::{
    platform::{Platform as _, UserInterface},
    types::ui::Status,
    virt::{self, StorageConfig, StoreConfig},
};
use trussed_core::types::{consent::Level, Bytes};
use usbd_ccid::Slots;

const CARDS: usize = 6;
const CLIENT_IDS: [&str; CARDS] = ["card1", "card2", "card3", "card4", "card5", "card6"];

static CONTACT: Channel = Channel::new();
static CONTACTLESS: Channel = Channel::new();
static CURRENT_SLOT: AtomicU8 = AtomicU8::new(0);
static SLOT_RESETS: AtomicU32 = AtomicU32::new(0);

#[derive(Parser)]
#[command(about = "Simulated multi-card OpenPGP token. TEST KEYS ONLY: the RNG is predictable.")]
struct Args {
    /// Unix socket on which the libusb shim reaches the simulated USB device.
    #[arg(long)]
    socket: PathBuf,
    /// Directory for the card contents (default: RAM only).
    #[arg(long)]
    state: Option<PathBuf>,
    /// Answer to touch requests.
    #[arg(long, value_enum, default_value_t = Touch::Accept)]
    touch: Touch,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Touch {
    Accept,
    Deny,
}

struct Ui {
    touch: Touch,
    boot: Instant,
    waiting: bool,
}

impl UserInterface for Ui {
    fn check_user_presence(&mut self) -> Level {
        match self.touch {
            Touch::Accept => Level::Normal,
            Touch::Deny => Level::None,
        }
    }

    fn set_status(&mut self, status: Status) {
        let waiting = status == Status::WaitingForUserPresence;
        if waiting && !self.waiting {
            eprintln!("touch requested");
        }
        self.waiting = waiting;
    }

    fn uptime(&mut self) -> core::time::Duration {
        self.boot.elapsed()
    }
}

fn main() {
    env_logger::init();
    let args = Args::parse();
    eprintln!("WARNING: simulated cards with a predictable RNG, use for test keys only");

    let store = match &args.state {
        Some(dir) => {
            std::fs::create_dir_all(dir).expect("failed to create state directory");
            StoreConfig {
                internal: StorageConfig::filesystem(dir.join("internal.bin")),
                external: StorageConfig::filesystem(dir.join("external.bin")),
                volatile: StorageConfig::ram(),
            }
        }
        None => StoreConfig::ram(),
    };

    virt::with_platform(store, |mut platform| {
        platform.user_interface().set_inner(Box::new(Ui {
            touch: args.touch,
            boot: Instant::now(),
            waiting: false,
        }));
        platform.run_clients_with_backends(
            CLIENT_IDS.map(|id| (id, BACKENDS)),
            Dispatch::with_hw_key(Bytes::from(b"multicard-sim")),
            |clients| {
                let mut slot = 0;
                let mut cards = clients.map(|client| {
                    slot += 1;
                    let mut options = Options::default();
                    options.serial = u32::to_be_bytes(slot);
                    Card::new(client, options)
                });
                let (requester, contact) = CONTACT.split().unwrap();
                let (_, contactless) = CONTACTLESS.split().unwrap();
                let slots = Slots {
                    count: CARDS as u8,
                    current: &CURRENT_SLOT,
                    resets: &SLOT_RESETS,
                };
                let socket = args.socket.clone();
                thread::spawn(move || usb::run(usb::Bus::default(), &socket, requester, slots));

                let mut sessions = [const { Session::new() }; CARDS];
                let mut dispatch = ApduDispatch::new(contact, contactless, &mut sessions)
                    .with_contact_slots(ContactSlots {
                        current: &CURRENT_SLOT,
                        resets: &SLOT_RESETS,
                    });
                let [first, others @ ..] = &mut cards;
                loop {
                    let [a, b, c, d, e] = &mut *others;
                    let slot_apps: &mut [&mut dyn App] = &mut [a, b, c, d, e];
                    dispatch.poll_slots(&mut [first], slot_apps);
                    thread::sleep(Duration::from_micros(200));
                }
            },
        )
    });
}
