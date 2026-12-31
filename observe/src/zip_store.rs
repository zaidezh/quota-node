//! Classic ZIP, bounded to 32-bit offsets and sizes.
use chrono::{Datelike, Timelike};
use std::io::{self, Write};
const CRC: [u32; 256] = {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = (c >> 1) ^ if c & 1 == 1 { 0xedb88320 } else { 0 };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};
pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes
        .iter()
        .fold(!0u32, |c, b| (c >> 8) ^ CRC[((c as u8) ^ b) as usize])
}
fn words(buf: &mut Vec<u8>, items: &[u16]) {
    for v in items {
        buf.extend(v.to_le_bytes());
    }
}
fn longs(buf: &mut Vec<u8>, items: &[u32]) {
    for v in items {
        buf.extend(v.to_le_bytes());
    }
}
pub fn write_zip(mut out: impl Write, files: &[(String, Vec<u8>)]) -> io::Result<()> {
    let invalid = || io::Error::other("invalid classic ZIP entry or size");
    let n = u16::try_from(files.len()).map_err(|_| invalid())?;
    let now = chrono::Local::now();
    let time = ((now.hour() << 11) | (now.minute() << 5) | (now.second() / 2)) as u16;
    let date = ((((now.year().clamp(1980, 2107) - 1980) as u32) << 9)
        | (now.month() << 5)
        | now.day()) as u16;
    let mut central = Vec::new();
    let mut offset = 0u32;
    for (name, data) in files {
        if name.contains(['\\', ':', '\0']) || name.split('/').any(|p| matches!(p, "" | "." | ".."))
        {
            return Err(invalid());
        }
        let len = u16::try_from(name.len()).map_err(|_| invalid())?;
        let size = u32::try_from(data.len()).map_err(|_| invalid())?;
        let mut header = Vec::new();
        longs(&mut header, &[0x04034b50]);
        words(&mut header, &[20, 1 << 11, 0, time, date]);
        longs(&mut header, &[crc32(data), size, size]);
        words(&mut header, &[len, 0]);
        out.write_all(&header)?;
        out.write_all(name.as_bytes())?;
        out.write_all(data)?;
        longs(&mut central, &[0x02014b50]);
        words(&mut central, &[20]);
        central.extend(&header[4..]);
        words(&mut central, &[0, 0, 0]);
        longs(&mut central, &[0, offset]);
        central.extend(name.as_bytes());
        offset = offset
            .checked_add(30 + u32::from(len))
            .and_then(|v| v.checked_add(size))
            .ok_or_else(invalid)?;
    }
    let length = u32::try_from(central.len()).map_err(|_| invalid())?;
    offset.checked_add(length).ok_or_else(invalid)?;
    longs(&mut central, &[0x06054b50]);
    words(&mut central, &[0, 0, n, n]);
    longs(&mut central, &[length, offset]);
    words(&mut central, &[0]);
    out.write_all(&central)?;
    out.flush()
}
#[test]
fn standard() {
    assert_eq!(crc32(b"123456789"), 0xcbf43926);
    let mut bytes = vec![];
    write_zip(
        &mut bytes,
        &[("中文.txt".into(), "诊断".as_bytes().to_vec())],
    )
    .unwrap();
    assert_eq!(&bytes[6..10], &[0, 8, 0, 0]);
    assert_eq!(&bytes[bytes.len() - 22..][..4], b"PK\x05\x06");
}

#[test]
fn python_interoperability() {
    use std::process::Command;
    let path = std::env::temp_dir().join(format!("{}.zip", crate::id()));
    write_zip(
        std::fs::File::create_new(&path).unwrap(),
        &[
            ("诊断/说明.txt".into(), "健康".as_bytes().to_vec()),
            ("empty".into(), vec![]),
        ],
    )
    .unwrap();
    let interpreter = if cfg!(windows) { "python" } else { "python3" };
    let check = Command::new(interpreter)
        .args([
            "-X",
            "utf8",
            "-c",
            r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as z:
    assert z.testzip() is None
    assert z.read('诊断/说明.txt').decode() == '健康'
    assert z.read('empty') == b''
    assert all(f.compress_type == 0 and f.flag_bits & 2048 for f in z.infolist())
"#,
        ])
        .arg(&path)
        .status()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(check.success());
}
