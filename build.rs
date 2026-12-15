//! Embeds `assets/icons/squeak.ico` as the Windows executable icon (MSVC).
//! No-op on non-Windows targets so Linux CI stays dependency-free.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/icons/squeak.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let ico_path = PathBuf::from("assets/icons/squeak.ico");
    let ico = fs::read(&ico_path).expect("failed to read assets/icons/squeak.ico");
    let res = build_icon_res(&ico).expect("invalid assets/icons/squeak.ico");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("squeak_icon.res");
    fs::write(&res_path, res).expect("failed to write squeak_icon.res");

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, &'static str> {
    if ico.len() < 6 {
        return Err("ICO header truncated");
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err("unexpected ICO header");
    }
    if ico.len() < 6 + count * 16 {
        return Err("ICO directory truncated");
    }

    let mut res = Vec::new();
    // Standard 32-byte Win32 .res file header (null resource).
    write_resource(&mut res, 0, 0, 0, 0, &[]);

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes());
    group_dir.extend_from_slice(&1u16.to_le_bytes());
    group_dir.extend_from_slice(&(count as u16).to_le_bytes());

    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const MEM_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
    const LANG_EN_US: u16 = 0x0409;

    for i in 0..count {
        let entry_off = 6 + i * 16;
        let entry = &ico[entry_off..entry_off + 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if offset.checked_add(size).is_none_or(|end| end > ico.len()) {
            return Err("ICO image payload out of bounds");
        }
        let icon_id = (i + 1) as u16;
        write_resource(
            &mut res,
            RT_ICON,
            icon_id,
            MEM_FLAGS,
            LANG_EN_US,
            &ico[offset..offset + size],
        );

        group_dir.extend_from_slice(&entry[0..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_resource(
        &mut res,
        RT_GROUP_ICON,
        1,
        MEM_FLAGS,
        LANG_EN_US,
        &group_dir,
    );
    Ok(res)
}

fn write_resource(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    mem_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    let pad = (4 - (out.len() & 3)) & 3;
    out.resize(out.len() + pad, 0);
}
