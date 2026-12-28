#![cfg(feature = "v3")]

mod common;
use std::fs::File;
use std::io::BufReader;

use backhand::kind::{BE_V3_0, Kind, LE_V3_0};
use backhand::v3::filesystem::reader::FilesystemReader;
use common::test_bin_unsquashfs_with_kind;
use test_log::test;
use tracing::info;

fn only_read(kind: Kind, og_path: &str, offset: u64, kind_str: &str) {
    let file = BufReader::new(File::open(og_path).unwrap());
    info!("calling from_reader");
    let _ = FilesystemReader::from_reader_with_offset_and_kind(file, offset, kind).unwrap();

    test_bin_unsquashfs_with_kind(og_path, Some(offset), true, false, Some(kind_str.to_string()));
}

#[test]
#[cfg(feature = "v3")]
fn test_v3_be() {
    common::download_asset("v3_be");
    only_read(
        Kind::from_const(BE_V3_0).unwrap(),
        "test-assets/test_v3_be/squashfs_v3_be.bin",
        0,
        "be_v3_0",
    );
}

#[test]
#[cfg(feature = "v3")]
fn test_v3_le() {
    common::download_asset("v3_le");
    only_read(
        Kind::from_const(LE_V3_0).unwrap(),
        "test-assets/test_v3_le/squashfs_v3_le.bin",
        0,
        "le_v3_0",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_be_lzma() {
    use backhand::kind::BE_V3_0_LZMA;

    common::download_asset("v3_be_lzma");
    only_read(
        Kind::from_const(BE_V3_0_LZMA).unwrap(),
        "test-assets/test_v3_be_lzma/squashfs_v3_be.lzma.bin",
        0,
        "be_v3_0_lzma",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_le_lzma() {
    use backhand::kind::LE_V3_0_LZMA;

    common::download_asset("v3_le_lzma");
    only_read(
        Kind::from_const(LE_V3_0_LZMA).unwrap(),
        "test-assets/test_v3_le_lzma/squashfs_v3_le.lzma.bin",
        0,
        "le_v3_0_lzma",
    );
}

#[test]
#[cfg(feature = "v3")]
fn test_v3_le_more() {
    use backhand::kind::LE_V3_0;

    common::download_asset("v3_le_more");
    only_read(
        Kind::from_const(LE_V3_0).unwrap(),
        "test-assets/test_v3_more/test_v3.sqfs",
        0,
        "le_v3_0",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_netgear() {
    use backhand::kind::NETGEAR_BE_V3_0_LZMA_STANDARD;

    common::download_asset("v3_netgear");
    only_read(
        Kind::from_const(NETGEAR_BE_V3_0_LZMA_STANDARD).unwrap(),
        "test-assets/test_v3_netgear/netgear_v3.sqsh",
        0,
        "netgear_be_v3_0_lzma_standard",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_lookup() {
    use backhand::kind::NETGEAR_BE_V3_0_LZMA_STANDARD;
    use backhand::v3::filesystem::node::{
        InnerNode, NodeHeader, SquashfsBlockDevice, SquashfsCharacterDevice, SquashfsDir,
        SquashfsSymlink,
    };
    use backhand::v3::squashfs::Squashfs;

    common::download_asset("v3_netgear");
    let file = BufReader::new(File::open("test-assets/test_v3_netgear/netgear_v3.sqsh").unwrap());
    let kind = Kind::from_const(NETGEAR_BE_V3_0_LZMA_STANDARD).unwrap();
    let squashfs = Squashfs::from_reader_with_offset_and_kind(file, 0, kind).unwrap();

    let block_device = SquashfsBlockDevice { device_number: 7936 };
    let character_device = SquashfsCharacterDevice { device_number: 1281 };
    let symlink = SquashfsSymlink { link: "busybox".into() };
    let expected = [
        ("/dev/mtdblock0", 0o666, 1327038342, InnerNode::BlockDevice(block_device)),
        ("/dev/console", 0o666, 1327038342, InnerNode::CharacterDevice(character_device)),
        ("/bin/addgroup", 0o777, 1327037049, InnerNode::Symlink(symlink)),
        ("/bin", 0o755, 1327037050, InnerNode::Dir(SquashfsDir::default())),
    ];
    for (path, permissions, mtime, inner) in expected {
        let node = squashfs.open(path).unwrap();
        assert_eq!(node.header, NodeHeader::new(permissions, 0, 0, mtime), "{path}");
        assert_eq!(node.inner, inner, "{path}");
    }
}

#[test]
fn test_v3_owner() {
    common::download_asset("v3_be");
    let file = BufReader::new(File::open("test-assets/test_v3_be/squashfs_v3_be.bin").unwrap());
    let kind = Kind::from_const(BE_V3_0).unwrap();
    let filesystem = FilesystemReader::from_reader_with_offset_and_kind(file, 0, kind).unwrap();
    let owners: Vec<_> =
        filesystem.files().map(|node| (node.header.uid, node.header.gid)).collect();
    assert_eq!(owners, [(1000, 1000); 3]);
}

#[test]
fn test_v3_default_kind() {
    common::download_asset("v3_le_more");
    let file = BufReader::new(File::open("test-assets/test_v3_more/test_v3.sqfs").unwrap());
    assert_eq!(FilesystemReader::from_reader(file).unwrap().files().count(), 9);
}

#[test]
#[cfg(feature = "v3")]
fn test_v3_more_deep_directory_structure() {
    use backhand::kind::LE_V3_0;

    common::download_asset("v3_le_more");
    only_read(
        Kind::from_const(LE_V3_0).unwrap(),
        "test-assets/test_v3_more/test_v3.sqfs",
        0,
        "le_v3_0",
    );
}

#[test]
#[cfg(feature = "v3")]
fn test_v3_many_dirs() {
    use backhand::kind::LE_V3_0;

    common::download_asset("v3_many_dirs");
    only_read(
        Kind::from_const(LE_V3_0).unwrap(),
        "test-assets/many_dirs_v3/many_dirs_v3.sqsh",
        0,
        "le_v3_0",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_openwrt() {
    use backhand::kind::BE_V3_0_LZMA;

    common::download_asset("v3_openwrt");
    only_read(
        Kind::from_const(BE_V3_0_LZMA).unwrap(),
        "test-assets/openwrt-ar71xx-root/openwrt-ar71xx-root.squashfs",
        0,
        "be_v3_0_lzma",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_lzma_swap() {
    use backhand::kind::LE_V3_1_LZMA_SWAP;

    common::download_asset("v3_le_lzma_swap");
    only_read(
        Kind::from_const(LE_V3_1_LZMA_SWAP).unwrap(),
        "test-assets/squashfs_v3_le_lzma_swap.sqfs",
        0,
        "le_v3_1_lzma_swap",
    );
}

#[test]
#[cfg(feature = "v3_lzma")]
fn test_v3_lzma_swap_standard() {
    use backhand::kind::LE_V3_0_LZMA_SWAP_STANDARD;

    common::download_asset("WNR1000v3");
    only_read(
        Kind::from_const(LE_V3_0_LZMA_SWAP_STANDARD).unwrap(),
        "test-assets/WNR1000v3.sqfs",
        0,
        "le_v3_0_lzma_swap_standard",
    );
}
