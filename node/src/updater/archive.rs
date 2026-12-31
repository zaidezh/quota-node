//! Canonical ustar subset. Reconstructing the header checks all fields,
//! including type, prefix, link target, checksum and unused bytes.
use super::{verify::*, Result};
use ring::digest::{Context, SHA256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub fn digest(path: &Path) -> Result<ReleaseFileDigest> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX {
        return Err("invalid_file_size_or_type".into());
    }
    let mut input = File::open(path)?.take(MAX + 1);
    let mut hash = Context::new(&SHA256);
    let mut buf = [0; 32768];
    let mut size = 0;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        size += n as u64;
    }
    if size != meta.len() {
        return Err("file_changed".into());
    }
    Ok(ReleaseFileDigest {
        size,
        sha256: hash
            .finish()
            .as_ref()
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect(),
    })
}
fn header(name: &str, size: u64) -> [u8; 512] {
    let mut h = [0; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..124].copy_from_slice(b"0000755\x000000000\x000000000\0");
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].fill(b'0');
    h[148..156].fill(b' ');
    h[156] = b'0';
    h[257..265].copy_from_slice(b"ustar\x0000");
    h[329..336].fill(b'0');
    h[337..344].fill(b'0');
    let sum = h.iter().map(|v| *v as usize).sum::<usize>();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h
}
fn padding(n: u64) -> usize {
    ((512 - n % 512) % 512) as usize
}
pub fn pack(out: &Path, paths: &[String]) -> Result<ReleaseAsset> {
    let filename = out
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| basename(s) && s.ends_with(".tar.zst"))
        .ok_or("invalid archive name")?;
    let mut inputs = BTreeMap::new();
    for p in paths {
        let path = PathBuf::from(p);
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| allowed_file(s))
            .ok_or("invalid executable")?
            .to_owned();
        if inputs.insert(name, path).is_some() {
            return Err("duplicate file".into());
        }
    }
    if inputs.is_empty() {
        return Err("missing files".into());
    }
    let mut files = BTreeMap::new();
    let mut z = zstd::Encoder::new(File::create_new(out)?, 15)?;
    for (name, path) in inputs {
        let d = digest(&path)?;
        z.write_all(&header(&name, d.size))?;
        if std::io::copy(&mut File::open(path)?.take(d.size + 1), &mut z)? != d.size {
            return Err("file_changed".into());
        }
        z.write_all(&[0; 512][..padding(d.size)])?;
        files.insert(name, d);
    }
    z.write_all(&[0; 1024])?;
    z.finish()?.sync_all()?;
    let ReleaseFileDigest { size, sha256 } = digest(out)?;
    Ok(ReleaseAsset {
        filename: filename.into(),
        size,
        sha256,
        files,
    })
}
pub fn verify_files(dir: &Path, a: &ReleaseAsset) -> Result<()> {
    for (name, d) in &a.files {
        if !allowed_file(name) || digest(&dir.join(name))? != *d {
            return Err("binary_digest_mismatch".into());
        }
    }
    Ok(())
}
pub fn extract(path: &Path, dir: &Path, a: &ReleaseAsset) -> Result<()> {
    let d = digest(path)?;
    if d.size != a.size || d.sha256 != a.sha256 {
        return Err("archive_digest_mismatch".into());
    }
    let mut z = zstd::Decoder::new(File::open(path)?)?.single_frame();
    z.window_log_max(27)?;
    fs::create_dir(dir)?;
    let mut remaining = a.files.iter().collect::<BTreeMap<_, _>>();
    while !remaining.is_empty() {
        let mut h = [0; 512];
        z.read_exact(&mut h)?;
        let name = std::str::from_utf8(&h[..100])?.trim_end_matches('\0');
        if !allowed_file(name) {
            return Err("invalid_tar_path".into());
        }
        let f = remaining
            .remove(&name.to_owned())
            .ok_or("unexpected_tar_entry")?;
        if f.size > MAX || h != header(name, f.size) {
            return Err("invalid_tar_header".into());
        }
        let mut file = File::create_new(dir.join(name))?;
        if std::io::copy(&mut z.by_ref().take(f.size), &mut file)? != f.size {
            return Err("truncated_tar".into());
        }
        file.sync_all()?;
        let mut pad = [0; 512];
        z.read_exact(&mut pad[..padding(f.size)])?;
        if pad != [0; 512] {
            return Err("invalid_tar_padding".into());
        }
    }
    let mut end = [0; 1024];
    z.read_exact(&mut end)?;
    if end != [0; 1024] || z.read(&mut [0])? != 0 || z.finish().read(&mut [0])? != 0 {
        return Err("trailing_archive_data".into());
    }
    verify_files(dir, a)
}
#[test]
fn rejects_unsafe_or_noncanonical_tar() {
    let dir = crate::regression::TestDir::new();
    let path = dir.0.join("bad.tar.zst");
    let name = "quota-node.exe";
    let mut symlink = header(name, 1);
    symlink[156] = b'2';
    for (i, h) in [
        header("../evil.exe", 1),
        header("/quota-node.exe", 1),
        symlink,
        header(name, MAX + 1),
        header(name, 1),
        header(name, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bytes = h.to_vec();
        bytes.resize(2048, 0);
        if i == 4 {
            bytes.push(1)
        }
        let mut compressed = zstd::encode_all(&bytes[..], 1).unwrap();
        if i == 5 {
            compressed.push(1)
        }
        fs::write(&path, compressed).unwrap();
        let d = digest(&path).unwrap();
        let a = ReleaseAsset {
            filename: "bad.tar.zst".into(),
            size: d.size,
            sha256: d.sha256,
            files: BTreeMap::from([(
                name.into(),
                ReleaseFileDigest {
                    size: 1,
                    sha256: "".into(),
                },
            )]),
        };
        let err = extract(&path, &dir.0.join(i.to_string()), &a).unwrap_err();
        assert!(
            matches!(
                err.to_string().as_str(),
                "invalid_tar_path" | "invalid_tar_header" | "trailing_archive_data"
            ),
            "{err}"
        );
    }
}
