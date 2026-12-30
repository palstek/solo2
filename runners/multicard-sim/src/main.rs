//! Several OpenPGP cards sharing one trussed service, each in its own reader slot.
//!
//! FOR TESTING ONLY: trussed's `virt` platform seeds its RNG with a constant, so
//! every key generated here is predictable.

use std::{net::SocketAddr, path::PathBuf, thread, time::Instant};

use clap::{Parser, ValueEnum};
use opcard::{
    virt::dispatch::{Dispatch, BACKENDS},
    Card, Options, VpiccCard,
};
use trussed::{
    platform::{Platform as _, UserInterface},
    types::ui::Status,
    virt::{self, StorageConfig, StoreConfig},
};
use trussed_core::types::{consent::Level, Bytes};

/// Must match the slot count of the vpcd driver.
const CARDS: usize = 6;
const CLIENT_IDS: [&str; CARDS] = ["card1", "card2", "card3", "card4", "card5", "card6"];
/// The APDU buffers live on the stack.
const STACK_SIZE: usize = 16 * 1024 * 1024;

#[derive(Parser)]
#[command(about = "Simulated multi-card OpenPGP token. TEST KEYS ONLY: the RNG is predictable.")]
struct Args {
    /// Port of the first vpcd slot; the following slots use the next ports.
    #[arg(long, default_value_t = vpicc::DEFAULT_PORT)]
    port: u16,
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
                thread::scope(|scope| {
                    for (slot, client) in clients.into_iter().enumerate() {
                        thread::Builder::new()
                            .name(CLIENT_IDS[slot].into())
                            .stack_size(STACK_SIZE)
                            .spawn_scoped(scope, move || {
                                let mut options = Options::default();
                                options.serial = (slot as u32 + 1).to_be_bytes();
                                let mut card = VpiccCard::new(Card::new(client, options));
                                let port = args.port + slot as u16;
                                let error = vpicc::connect_socket(SocketAddr::from((
                                    vpicc::DEFAULT_HOST,
                                    port,
                                )))
                                .and_then(|connection| connection.run(&mut card))
                                .unwrap_err();
                                eprintln!("slot {slot}: {error}");
                            })
                            .expect("failed to spawn card thread");
                    }
                })
            },
        )
    });
}
