//! Embeds `assets/shaderpaint.ico` as the exe's icon (Explorer, shortcuts, the taskbar). The .ico becomes a compiled
//! resource file (.res: one RT_ICON per image and an RT_GROUP_ICON, id 1) that MSVC's linker takes directly, so
//! no resource compiler or extra crate is needed. Regenerate the .ico with `Claude/icon/make_icon.py`.

use std::path::{Path, PathBuf};

/// The group icon's resource id (`main.rs` loads the window icon from it).
const ICON_ID: u16 = 1;
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

/// One resource: header (ordinal type and name, neutral language) then the data, both DWORD-aligned.
fn resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    out.extend([0xFFFFu16, kind, 0xFFFF, id].iter().flat_map(|word| word.to_le_bytes()));
    out.extend(0u32.to_le_bytes()); // DataVersion
    out.extend(flags.to_le_bytes());
    out.extend(0u16.to_le_bytes()); // LanguageId: neutral
    out.extend(0u32.to_le_bytes()); // Version
    out.extend(0u32.to_le_bytes()); // Characteristics
    out.extend(data);
    out.resize(out.len().div_ceil(4) * 4, 0);
}

fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The .ico's images as RT_ICON resources and its directory as the RT_GROUP_ICON.
fn res_from_ico(ico: &[u8]) -> Vec<u8> {
    assert!(read_u16(ico, 0) == 0 && read_u16(ico, 2) == 1, "not an .ico");
    let count: usize = read_u16(ico, 4) as usize;
    let mut out: Vec<u8> = Vec::new();
    // A .res file starts with an empty resource
    resource(&mut out, 0, 0, 0, &[]);
    let mut group: Vec<u8> = Vec::new();
    group.extend([0u16, 1, count as u16].iter().flat_map(|word| word.to_le_bytes()));
    for index in 0..count {
        let entry: &[u8] = &ico[6 + index * 16..6 + (index + 1) * 16];
        let (size, offset): (u32, u32) = (read_u32(entry, 8), read_u32(entry, 12));
        let image: &[u8] = &ico[offset as usize..(offset + size) as usize];
        let id: u16 = index as u16 + 1;
        resource(&mut out, RT_ICON, id, 0x1010, image);
        // GRPICONDIRENTRY: the ICONDIRENTRY's first 12 bytes, then the RT_ICON id instead of the file offset
        group.extend(&entry[..12]);
        group.extend(id.to_le_bytes());
    }
    resource(&mut out, RT_GROUP_ICON, ICON_ID, 0x1030, &group);
    out
}

fn main() {
    let ico_path: &Path = Path::new("assets/shaderpaint.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let ico: Vec<u8> = std::fs::read(ico_path).expect("assets/shaderpaint.ico");
    let res_path: PathBuf = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("shaderpaint.res");
    std::fs::write(&res_path, res_from_ico(&ico)).expect("write the .res");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}
