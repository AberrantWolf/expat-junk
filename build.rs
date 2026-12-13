//! Build script: embeds `assets/icon.ico` into the Windows `.exe` binary as a
//! standard Win32 `RT_GROUP_ICON` / `RT_ICON` `.res` object so Explorer and
//! "Open With" show the application icon without requiring external crates or
//! locating `rc.exe`.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    let ico = std::fs::read("assets/icon.ico").expect("reading assets/icon.ico");
    let res = ico_to_win32_res(&ico).expect("valid assets/icon.ico");
    verify_win32_res(&res, u16::from_le_bytes([ico[4], ico[5]]) as usize)
        .expect("generated Win32 .res is valid");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        let out_dir = std::env::var_os("OUT_DIR").expect("OUT_DIR set by Cargo");
        let res_path = Path::new(&out_dir).join("expat-junk-icon.res");
        std::fs::write(&res_path, res).expect("writing icon .res");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn ico_to_win32_res(ico: &[u8]) -> Result<Vec<u8>, &'static str> {
    if ico.len() < 6 {
        return Err("ICO header too short");
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let kind = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || kind != 1 || count == 0 {
        return Err("invalid ICO header");
    }
    let dir_end = 6 + count * 16;
    if ico.len() < dir_end {
        return Err("ICO directory truncated");
    }

    let mut res = Vec::with_capacity(ico.len() + 256);
    // Mandatory 32-byte empty dummy resource entry at the start of every .res file.
    write_res_entry(&mut res, 0, 0, 0, 0, &[]);

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&ico[0..6]);

    for i in 0..count {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset
            .checked_add(size)
            .ok_or("ICO image offset overflow")?;
        if end > ico.len() {
            return Err("ICO image payload out of bounds");
        }
        let icon_id = (i + 1) as u16;
        // RT_ICON = 3, MOVEABLE | DISCARDABLE = 0x1010.
        write_res_entry(&mut res, 3, icon_id, 0x1010, 0x0000, &ico[offset..end]);

        // GRPICONDIRENTRY: first 12 bytes of ICONDIRENTRY + u16 resource ID.
        group_dir.extend_from_slice(&entry[0..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, ID = 1, MOVEABLE | PURE | DISCARDABLE = 0x1030.
    write_res_entry(&mut res, 14, 1, 0x1030, 0x0000, &group_dir);
    Ok(res)
}

fn write_res_entry(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&type_id.to_le_bytes()); // TYPE ordinal
    out.extend_from_slice(&[0xFF, 0xFF]);
    out.extend_from_slice(&name_id.to_le_bytes()); // NAME ordinal
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&language_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn verify_win32_res(res: &[u8], expected_icons: usize) -> Result<(), &'static str> {
    if !res.len().is_multiple_of(4) {
        return Err(".res total length not 4-byte aligned");
    }
    let mut pos = 0usize;
    let mut entry_index = 0usize;
    let mut icon_count = 0usize;
    let mut group_count = 0usize;

    while pos < res.len() {
        if pos + 32 > res.len() {
            return Err("truncated .res header");
        }
        let data_size = u32::from_le_bytes(res[pos..pos + 4].try_into().unwrap()) as usize;
        let header_size = u32::from_le_bytes(res[pos + 4..pos + 8].try_into().unwrap()) as usize;
        if header_size != 32 {
            return Err("unexpected .res header size");
        }
        let type_marker = u16::from_le_bytes([res[pos + 8], res[pos + 9]]);
        let type_id = u16::from_le_bytes([res[pos + 10], res[pos + 11]]);
        let name_marker = u16::from_le_bytes([res[pos + 12], res[pos + 13]]);
        let name_id = u16::from_le_bytes([res[pos + 14], res[pos + 15]]);
        if type_marker != 0xFFFF || name_marker != 0xFFFF {
            return Err("expected ordinal TYPE/NAME markers");
        }
        if entry_index == 0 {
            if data_size != 0 || type_id != 0 || name_id != 0 {
                return Err("missing 32-byte null prelude entry");
            }
        } else if type_id == 3 {
            icon_count += 1;
            if name_id as usize != icon_count || data_size == 0 {
                return Err("invalid RT_ICON entry");
            }
        } else if type_id == 14 {
            group_count += 1;
            if name_id != 1 || data_size != 6 + expected_icons * 14 {
                return Err("invalid RT_GROUP_ICON entry");
            }
        } else {
            return Err("unexpected resource type");
        }
        let padded_data = (data_size + 3) & !3;
        pos = pos
            .checked_add(header_size + padded_data)
            .ok_or(".res offset overflow")?;
        if pos > res.len() {
            return Err("truncated .res payload");
        }
        entry_index += 1;
    }

    if icon_count != expected_icons || group_count != 1 {
        return Err("unexpected icon/group count in .res");
    }
    Ok(())
}
