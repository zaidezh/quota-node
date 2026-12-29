#[path = "../build.rs"]
mod build;

const ICO: &[u8] = include_bytes!("../assets/icon.ico");

fn word(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}

fn dword(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

fn take<'a>(res: &mut &'a [u8], kind: u16, id: u16) -> &'a [u8] {
    let len = dword(res, 0);
    assert_eq!(dword(res, 4), 32);
    assert_eq!(word(res, 8), 0xffff);
    assert_eq!(word(res, 10), kind);
    assert_eq!(word(res, 12), 0xffff);
    assert_eq!(word(res, 14), id);
    assert_eq!(&res[16..20], &[0; 4]);
    assert_eq!(&res[22..32], &[0; 10]);
    let (record, rest) = res.split_at(32 + len.next_multiple_of(4));
    assert!(record[32 + len..].iter().all(|&b| b == 0));
    *res = rest;
    &record[32..32 + len]
}

#[test]
fn win32_icon_records_match_ico_directory() {
    let bytes = build::icon_resources(ICO);
    let mut res = bytes.as_slice();
    assert!(take(&mut res, 0, 0).is_empty());
    let count = word(ICO, 4);
    assert!(count >= 2);
    for id in 1..=count {
        let entry = &ICO[6 + usize::from(id - 1) * 16..];
        let offset = dword(entry, 12);
        assert_eq!(take(&mut res, 3, id), &ICO[offset..offset + dword(entry, 8)]);
    }
    let group = take(&mut res, 14, 1);
    assert_eq!(&group[..6], &ICO[..6]);
    assert_eq!(group.len(), 6 + 14 * usize::from(count));
    for (i, entry) in group[6..].chunks_exact(14).enumerate() {
        assert_eq!(&entry[..12], &ICO[6 + i * 16..18 + i * 16]);
        assert_eq!(word(entry, 12) as usize, i + 1);
    }
    assert!(res.is_empty());
}

#[test]
#[should_panic(expected = "truncated ICO image")]
fn rejects_truncated_image() {
    build::icon_resources(&ICO[..ICO.len() - 1]);
}
