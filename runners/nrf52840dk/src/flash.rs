//! NVMC-backed littlefs2 0.7 storage for the nRF52840 internal flash region.
//!
//! The region sits between the app and the bootloader; `build.rs` defines it per
//! board.
//! Reads bypass `Nvmc` via memory-mapped flash (no state mutation needed).
//! Writes/erases go through `Nvmc` (handles NVMC.READY waits + page semantics).

use embedded_storage::nor_flash::NorFlash;
use generic_array::typenum::{U1, U512};
use nrf52840_hal::nvmc::Nvmc;
use nrf52840_pac::NVMC;

use littlefs2::driver::Storage;
use littlefs2::io::{Error as LfsError, Result as LfsResult};

include!(concat!(env!("OUT_DIR"), "/layout.rs"));
pub const PAGE_SIZE: usize = 4096;
pub const FS_BLOCK_COUNT: usize = FILESYSTEM_LEN / PAGE_SIZE;

/// Start of the bootloader according to UICR.NRFFW[0] and the last words of the MBR,
/// the two places where the MBR looks it up.
fn bootloader_start() -> Option<usize> {
    const MBR_BOOTLOADER_ADDR: *const u32 = 0xFF8 as *const u32;
    let uicr = unsafe { (*nrf52840_pac::UICR::PTR).nrffw[0].read().bits() };
    let mbr = unsafe { MBR_BOOTLOADER_ADDR.read_volatile() };
    match uicr.min(mbr) {
        u32::MAX => None,
        start => Some(start as usize),
    }
}

pub struct InternalFlashStorage {
    nvmc: Nvmc<NVMC>,
}

impl InternalFlashStorage {
    pub fn new(nvmc: NVMC) -> Self {
        // Overwriting the bootloader would leave no way to flash the board over USB.
        match bootloader_start() {
            Some(start) => assert!(start >= FILESYSTEM_BASE + FILESYSTEM_LEN),
            // A DK can do without a bootloader, it has a debug probe.
            None if cfg!(feature = "board-apr") => panic!(),
            None => {}
        }

        let storage: &'static mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(FILESYSTEM_BASE as *mut u8, FILESYSTEM_LEN) };
        Self {
            nvmc: Nvmc::new(nvmc, storage),
        }
    }
}

impl Storage for InternalFlashStorage {
    const READ_SIZE: usize = 4;
    const WRITE_SIZE: usize = 4;
    const BLOCK_SIZE: usize = PAGE_SIZE;
    const BLOCK_COUNT: usize = FS_BLOCK_COUNT;
    const BLOCK_CYCLES: isize = -1;
    // Files up to this size share a block with their directory.
    type CACHE_SIZE = U512;
    type LOOKAHEAD_SIZE = U1;

    fn read(&mut self, off: usize, buf: &mut [u8]) -> LfsResult<usize> {
        // Memory-mapped read. Equivalent to `self.nvmc.read(...)` but skips
        // the NVMC.READY wait (reads don't need it). littlefs is supposed to
        // keep off+len within BLOCK_COUNT * BLOCK_SIZE, but we re-check
        // before constructing the raw slice — an out-of-bounds read here
        // would land outside the dedicated FS region.
        let end = off.checked_add(buf.len()).ok_or(LfsError::IO)?;
        if end > FILESYSTEM_LEN {
            return Err(LfsError::IO);
        }
        let src =
            unsafe { core::slice::from_raw_parts((FILESYSTEM_BASE + off) as *const u8, buf.len()) };
        buf.copy_from_slice(src);
        Ok(buf.len())
    }

    fn write(&mut self, off: usize, data: &[u8]) -> LfsResult<usize> {
        self.nvmc
            .write(off as u32, data)
            .map_err(|_| LfsError::IO)?;
        Ok(data.len())
    }

    fn erase(&mut self, off: usize, len: usize) -> LfsResult<usize> {
        self.nvmc
            .erase(off as u32, (off + len) as u32)
            .map_err(|_| LfsError::IO)?;
        Ok(len)
    }
}
