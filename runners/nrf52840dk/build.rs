use std::{env, fs, path::PathBuf};

/// Flash layout: app, littlefs, bootloader. The bootloader of each board defines
/// where the app starts and where the filesystem must end.
struct Layout {
    app: u32,
    filesystem: u32,
    end: u32,
}

fn main() {
    let layout = if env::var_os("CARGO_FEATURE_BOARD_APR").is_some() {
        // Behind MBR and SoftDevice. The UF2 bootloader starts at 0xF4000 and
        // reserves the 28 KiB before it for application data.
        Layout {
            app: 0x2_6000,
            filesystem: 0x8_0000,
            end: 0xE_D000,
        }
    } else {
        // Behind the MBR, see dfu/README.md.
        Layout {
            app: 0x1000,
            filesystem: 0xA_4000,
            end: 0xF_4000,
        }
    };

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // The MBR uses the first 8 bytes of RAM.
    let memory = format!(
        "MEMORY\n{{\n  FLASH : ORIGIN = {:#010x}, LENGTH = {:#x}\n  RAM : ORIGIN = 0x20000008, LENGTH = 0x3fff8\n}}\n",
        layout.app,
        layout.filesystem - layout.app,
    );
    fs::write(out.join("memory.x"), memory).unwrap();
    let constants = format!(
        "pub const FILESYSTEM_BASE: usize = {:#x};\npub const FILESYSTEM_LEN: usize = {:#x};\n",
        layout.filesystem,
        layout.end - layout.filesystem,
    );
    fs::write(out.join("layout.rs"), constants).unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=build.rs");
}
