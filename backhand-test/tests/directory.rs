//! Directories written by [`FilesystemWriter`] compared with mksquashfs

#![cfg(all(feature = "xz", feature = "__test_unsquashfs"))]

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;

use backhand::v4::inode::InodeInner;
use backhand::v4::squashfs::Squashfs;
use backhand::{FilesystemReader, FilesystemWriter};

/// Link count of each directory, and whether it has an extended inode
fn directories(image: &[u8]) -> BTreeMap<PathBuf, (u32, bool)> {
    let squashfs = Squashfs::from_reader(Cursor::new(image.to_vec())).unwrap();
    let reader = FilesystemReader::from_reader(Cursor::new(image.to_vec())).unwrap();
    let mut directories = BTreeMap::new();
    for node in reader.files() {
        let links = match &squashfs.inodes[&node.inode_number.unwrap()].inner {
            InodeInner::BasicDirectory(dir) => (dir.link_count, false),
            InodeInner::ExtendedDirectory(dir) => (dir.link_count, true),
            _ => continue,
        };
        directories.insert(node.fullpath.clone(), links);
    }
    directories
}

/// Only subdirectories add to the link count of a directory
#[test]
fn test_directory_link_count() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("dirs/a/b")).unwrap();
    std::fs::create_dir_all(src.join("dirs/c")).unwrap();
    std::fs::create_dir_all(src.join("empty")).unwrap();
    std::fs::write(src.join("dirs/file"), b"file").unwrap();
    std::fs::write(src.join("file"), b"file").unwrap();
    // too large for a basic directory inode
    std::fs::create_dir_all(src.join("large/dir")).unwrap();
    for i in 0..400 {
        std::fs::write(src.join("large").join(format!("{i:0200}")), b"").unwrap();
    }

    let image = tmp.path().join("image.squashfs");
    let output = Command::new("mksquashfs")
        .arg(&src)
        .arg(&image)
        .args(["-comp", "xz", "-noappend", "-no-xattrs", "-quiet"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let image = std::fs::read(&image).unwrap();

    let reader = FilesystemReader::from_reader(Cursor::new(image.clone())).unwrap();
    let mut written = Cursor::new(vec![]);
    FilesystemWriter::from_fs_reader(&reader).unwrap().write(&mut written).unwrap();

    let expected = directories(&image);
    assert_eq!(expected[&PathBuf::from("/")], (5, false));
    assert_eq!(expected[&PathBuf::from("/large")], (3, true));
    assert_eq!(directories(written.get_ref()), expected);
}
