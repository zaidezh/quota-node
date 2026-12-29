#[cfg(not(test))]
fn main() {
    use std::{env, fs, path::PathBuf};

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let ico = fs::read("assets/icon.ico").expect("read application icon");
    let res_path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("quota-gpui.res");
    fs::write(&res_path, icon_resources(&ico)).expect("write Windows icon resources");
    println!("cargo:rustc-link-arg-bin=quota-gpui={}", res_path.display());
}

// Win32 .res records with ordinal type and name have a fixed 32-byte header.
fn record(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for word in [0xffff, kind, 0xffff, id] {
        out.extend(word.to_le_bytes());
    }
    out.extend(0u32.to_le_bytes()); // DataVersion
    out.extend(flags.to_le_bytes());
    out.extend([0; 10]); // neutral language, version and characteristics
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

pub fn icon_resources(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;

    assert!(ico.len() >= 6 && ico[..4] == [0, 0, 1, 0], "invalid ICO");
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let end = 6 + usize::from(count) * 16;
    assert!(count > 0 && end <= ico.len(), "invalid ICO directory");

    let mut res = Vec::new();
    record(&mut res, 0, 0, 0, &[]); // required null resource
    let mut group = ico[..6].to_vec();
    for (id, entry) in (1..=count).zip(ico[6..end].chunks_exact(16)) {
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        assert!(offset >= end && size > 0, "invalid ICO image");
        let image = ico
            .get(offset..)
            .and_then(|tail| tail.get(..size))
            .expect("truncated ICO image");
        record(&mut res, RT_ICON, id, 0x1010, image);

        // GRPICONDIRENTRY replaces the file offset with a 16-bit resource ID.
        group.extend(&entry[..12]);
        group.extend(id.to_le_bytes());
    }
    record(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);
    res
}
