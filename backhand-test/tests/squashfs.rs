//! Opening single paths must give the same nodes and data as reading the full image

mod common;

use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use backhand::kind::{self, Kind};
use backhand::{
    BackhandError, BufReadSeek, FilesystemReader, FilesystemWriter, InnerNode, Node, NodeHeader,
    Squashfs, SquashfsBlockDevice, SquashfsCharacterDevice, SquashfsDir, SquashfsFileReader,
    SquashfsSymlink,
};

/// Open each path of an image with both readers, and compare the results
fn assert_same<R, F, K>(open_image: F, offset: u64, kind: K)
where
    R: BufReadSeek,
    F: Fn() -> R,
    K: Fn() -> Kind,
{
    let full =
        FilesystemReader::from_reader_with_offset_and_kind(open_image(), offset, kind()).unwrap();
    let squashfs =
        Squashfs::from_reader_with_offset_and_kind(open_image(), offset, kind()).unwrap();

    for expected in full.files() {
        let path = &expected.fullpath;
        let node = squashfs.open(path).unwrap();
        assert_same_node(&node, expected);

        match (&node.inner, &expected.inner) {
            (InnerNode::File(file), InnerNode::File(expected_file)) => {
                let mut content = vec![];
                squashfs.file(file).reader().read_to_end(&mut content).unwrap();
                let mut expected_content = vec![];
                full.file(expected_file).reader().read_to_end(&mut expected_content).unwrap();
                assert!(content == expected_content, "{}: content differs", path.display());
            }
            (InnerNode::Dir(_), InnerNode::Dir(_)) => {
                let mut children = squashfs.read_dir(path).unwrap();
                children.sort();
                let expected_children: Vec<_> =
                    full.files().filter(|node| node.fullpath.parent() == Some(path)).collect();
                assert_eq!(children.len(), expected_children.len(), "{}", path.display());
                for (child, expected_child) in children.iter().zip(expected_children) {
                    assert_same_node(child, expected_child);
                }
            }
            _ => {}
        }
    }
}

fn assert_same_node(node: &Node<SquashfsFileReader>, expected: &Node<SquashfsFileReader>) {
    assert_eq!(node.fullpath, expected.fullpath);
    assert_eq!(node.header, expected.header, "{}", expected.fullpath.display());
    assert_eq!(node.inner, expected.inner, "{}", expected.fullpath.display());
    assert_eq!(node.inode_number, expected.inode_number, "{}", expected.fullpath.display());
}

fn assert_same_asset(name: &str, path: &str, offset: u64) {
    common::download_asset(name);
    let open_image = || BufReader::new(File::open(path).unwrap());
    assert_same(open_image, offset, || Kind::from_const(kind::LE_V4_0).unwrap());
}

fn assert_same_image(image: &[u8]) {
    assert_same(|| Cursor::new(image), 0, || Kind::from_const(kind::LE_V4_0).unwrap());
}

fn write_image(fs: &mut FilesystemWriter) -> Vec<u8> {
    let mut image = Cursor::new(vec![]);
    fs.write(&mut image).unwrap();
    image.into_inner()
}

#[test]
#[cfg(feature = "any-xz")]
fn test_image_at_offset() {
    let path = "test-assets/test_openwrt_tplink_archera7v5/openwrt-22.03.2-ath79-generic-tplink_archer-a7-v5-squashfs-factory.bin";
    assert_same_asset("openwrt_tplink_archera7v5", path, 0x225fd0);
}

#[test]
#[cfg(feature = "any-gzip")]
fn test_big_endian() {
    common::download_asset("non_standard_be_v4_0");
    let path = "test-assets/non_standard_be_v4_0/squashfs_v4.unblob.bin";
    let open_image = || BufReader::new(File::open(path).unwrap());
    assert_same(open_image, 0, || Kind::from_const(kind::BE_V4_0).unwrap());
}

#[test]
#[cfg(feature = "any-xz")]
fn test_inode_larger_than_metadata_block() {
    let content: Vec<u8> = (0..10_000 * 4096_u32).map(|i| (i / 4096) as u8).collect();
    let mut fs = FilesystemWriter::default();
    fs.set_block_size(4096);
    fs.push_file(Cursor::new(&content), "a", NodeHeader::default()).unwrap();
    fs.push_file(Cursor::new(b"small"), "b", NodeHeader::default()).unwrap();
    assert_same_image(&write_image(&mut fs));
}

#[test]
#[cfg(feature = "any-xz")]
fn test_paths() {
    let mut fs = FilesystemWriter::default();
    fs.push_dir("dir", NodeHeader::default()).unwrap();
    fs.push_file(Cursor::new(b"content"), "dir/file", NodeHeader::default()).unwrap();
    fs.push_symlink("dir", "link", NodeHeader::default()).unwrap();
    let squashfs = Squashfs::from_reader(Cursor::new(write_image(&mut fs))).unwrap();

    for path in ["/dir/file", "dir/file", "./dir/../dir/file"] {
        assert_eq!(squashfs.open(path).unwrap().fullpath, Path::new("/dir/file"), "{path}");
    }
    for path in ["missing", "dir/missing", "dir/fil", "dir/file/child", "link/file"] {
        assert!(matches!(squashfs.open(path), Err(BackhandError::FileNotFound)), "{path}");
        assert!(matches!(squashfs.read_dir(path), Err(BackhandError::FileNotFound)), "{path}");
    }
    for path in ["dir/file", "link"] {
        assert!(matches!(squashfs.read_dir(path), Err(BackhandError::UnexpectedInode)), "{path}");
    }
}

/// Return an image that has one node of each type
#[cfg(feature = "any-xz")]
fn image_with_all_types() -> Vec<u8> {
    let header = NodeHeader::new(0o640, 0, 0, 5);
    let mut fs = FilesystemWriter::default();
    fs.set_time(768);
    fs.push_block_device(1, "block", header).unwrap();
    fs.push_char_device(2, "char", header).unwrap();
    fs.push_dir("dir", header).unwrap();
    fs.push_fifo("fifo", header).unwrap();
    fs.push_socket("socket", header).unwrap();
    fs.push_symlink("target", "symlink", header).unwrap();
    write_image(&mut fs)
}

#[test]
#[cfg(feature = "any-xz")]
fn test_all_types() {
    let image = image_with_all_types();
    let direct = FilesystemReader::from_reader(Cursor::new(&image)).unwrap();
    let from_squashfs =
        Squashfs::from_reader(Cursor::new(&image)).unwrap().into_filesystem_reader().unwrap();

    let expected = [
        ("/", InnerNode::Dir(SquashfsDir::default())),
        ("/block", InnerNode::BlockDevice(SquashfsBlockDevice { device_number: 1 })),
        ("/char", InnerNode::CharacterDevice(SquashfsCharacterDevice { device_number: 2 })),
        ("/dir", InnerNode::Dir(SquashfsDir::default())),
        ("/fifo", InnerNode::NamedPipe),
        ("/socket", InnerNode::Socket),
        ("/symlink", InnerNode::Symlink(SquashfsSymlink { link: "target".into() })),
    ];
    for filesystem in [direct, from_squashfs] {
        let nodes: Vec<_> = filesystem
            .files()
            .map(|node| (node.fullpath.to_str().unwrap(), node.inner.clone()))
            .collect();
        assert_eq!(nodes, expected);
        assert_eq!(filesystem.mod_time, 768);
    }
}

#[test]
#[cfg(feature = "any-xz")]
fn test_wrong_inode_count_is_an_error() {
    const INODE_COUNT_POSITION: usize = 4;
    let mut image = image_with_all_types();
    image[INODE_COUNT_POSITION] += 1;
    let result = FilesystemReader::from_reader(Cursor::new(image));
    assert!(matches!(result, Err(BackhandError::CorruptedOrInvalidSquashfs)));
}

#[test]
#[cfg(feature = "any-xz")]
fn test_corrupt_images_do_not_panic() {
    let mut fs = FilesystemWriter::default();
    fs.push_dir("dir", NodeHeader::default()).unwrap();
    fs.push_file(Cursor::new([7; 5000]), "dir/file", NodeHeader::default()).unwrap();
    fs.push_symlink("dir", "link", NodeHeader::default()).unwrap();
    fs.set_no_padding();
    let image = write_image(&mut fs);

    let mut rng = fastrand::Rng::with_seed(768);
    for _ in 0..20_000 {
        let mut corrupt = image.clone();
        for _ in 0..rng.usize(1..4) {
            let position = rng.usize(..corrupt.len());
            corrupt[position] = rng.u8(..);
        }
        let Ok(squashfs) = Squashfs::from_reader(Cursor::new(corrupt)) else { continue };
        let _ = squashfs.open("dir/file");
        let _ = squashfs.open("link");
        let _ = squashfs.read_dir("/");
        let _ = squashfs.read_dir("dir");
        let _ = squashfs.into_subtree("/");
    }
}

/// Reader that counts the bytes read from it
struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.count.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

impl<R: BufRead> BufRead for CountingReader<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.count.fetch_add(amount as u64, Ordering::Relaxed);
        self.inner.consume(amount)
    }
}

impl<R: Seek> Seek for CountingReader<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(position)
    }
}

#[test]
#[cfg(feature = "any-xz")]
fn test_open_reads_only_part_of_the_tables() {
    let mut fs = FilesystemWriter::default();
    let mut rng = fastrand::Rng::with_seed(768);
    for dir in 0..50 {
        fs.push_dir(format!("dir{dir}"), NodeHeader::default()).unwrap();
        for _ in 0..100 {
            // Random names and times do not compress well, so both tables are large
            let name: String = (0..40).map(|_| rng.alphanumeric()).collect();
            let header = NodeHeader::new(0o755, 0, 0, rng.u32(..));
            fs.push_dir(format!("dir{dir}/{name}"), header).unwrap();
        }
    }
    let image = write_image(&mut fs);

    let count = Arc::new(AtomicU64::new(0));
    let new_reader =
        || CountingReader { inner: Cursor::new(image.clone()), count: Arc::clone(&count) };
    FilesystemReader::from_reader(new_reader()).unwrap();
    let full_count = count.swap(0, Ordering::Relaxed);

    let squashfs = Squashfs::from_reader(new_reader()).unwrap();
    assert_eq!(squashfs.read_dir("dir25").unwrap().len(), 100);
    let lookup_count = count.swap(0, Ordering::Relaxed);
    assert!(
        lookup_count * 10 < full_count,
        "lookup: {lookup_count} bytes, full: {full_count} bytes"
    );

    squashfs.open("dir25").unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 0, "the second lookup uses the decoded blocks");
}
