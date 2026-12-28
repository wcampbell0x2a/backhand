//! Hard links in images read by [`FilesystemReader`] and written by [`FilesystemWriter`]
//!
//! All names of a hard-linked file point at one inode. [`Node::inode_number`] shows which nodes
//! share an inode, while files that mksquashfs only deduplicated keep inodes of their own.

#![cfg(feature = "xz")]

use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;

use backhand::{FilesystemReader, FilesystemWriter};

#[test]
#[cfg(feature = "__test_unsquashfs")]
fn test_mksquashfs_hard_links() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("dir")).unwrap();
    std::fs::write(src.join("a"), b"linked").unwrap();
    std::fs::hard_link(src.join("a"), src.join("dir/b")).unwrap();
    // same content, but not a link
    std::fs::write(src.join("copy"), b"linked").unwrap();

    let image = tmp.path().join("image.squashfs");
    let output = Command::new("mksquashfs")
        .arg(&src)
        .arg(&image)
        .args(["-comp", "xz", "-noappend", "-no-xattrs", "-quiet"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    let image = std::fs::read(&image).unwrap();
    let reader = FilesystemReader::from_reader(Cursor::new(image)).unwrap();
    let inodes: HashMap<PathBuf, u32> =
        reader.files().map(|node| (node.fullpath.clone(), node.inode_number.unwrap())).collect();
    let inode = |path: &str| inodes[&PathBuf::from(path)];

    assert_eq!(inode("/a"), inode("/dir/b"));
    assert_ne!(inode("/a"), inode("/copy"));
    assert_ne!(inode("/"), inode("/dir"));
}

/// Hard links survive reading an image and writing it again
#[test]
#[cfg(all(unix, feature = "__test_unsquashfs"))]
fn test_write_hard_links() {
    use std::os::unix::fs::MetadataExt;

    // stored in a fragment, and in blocks
    for size in [10, 300_000] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let data = vec![7; size];
        std::fs::create_dir_all(src.join("dir")).unwrap();
        std::fs::write(src.join("a"), &data).unwrap();
        std::fs::hard_link(src.join("a"), src.join("dir/b")).unwrap();
        std::fs::hard_link(src.join("a"), src.join("replaced")).unwrap();
        // same content, but not a link
        std::fs::write(src.join("copy"), &data).unwrap();

        let image = tmp.path().join("image.squashfs");
        let output = Command::new("mksquashfs")
            .arg(&src)
            .arg(&image)
            .args(["-comp", "xz", "-noappend", "-no-xattrs", "-quiet"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

        let image = std::fs::read(&image).unwrap();
        let reader = FilesystemReader::from_reader(Cursor::new(image)).unwrap();
        let mut writer = FilesystemWriter::from_fs_reader(&reader).unwrap();
        writer.replace_file("replaced", Cursor::new(b"new")).unwrap();
        let written = tmp.path().join("written.squashfs");
        writer.write(std::fs::File::create(&written).unwrap()).unwrap();

        let out = tmp.path().join("out");
        let output = Command::new("unsquashfs")
            .args(["-no-xattrs", "-d"])
            .arg(&out)
            .arg(&written)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

        let inode = |path: &str| {
            let metadata = std::fs::metadata(out.join(path)).unwrap();
            (metadata.ino(), metadata.nlink())
        };
        assert_eq!(inode("a"), inode("dir/b"));
        assert_eq!(inode("a").1, 2);
        assert_eq!(inode("copy").1, 1);
        assert_eq!(inode("replaced").1, 1);
        for path in ["a", "dir/b", "copy"] {
            assert!(std::fs::read(out.join(path)).unwrap() == data, "{path}");
        }
        assert_eq!(std::fs::read(out.join("replaced")).unwrap(), b"new");
    }
}
