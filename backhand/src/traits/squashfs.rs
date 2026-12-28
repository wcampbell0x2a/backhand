//! Read single files and directories without reading the full inode and directory tables

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::io::SeekFrom;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use deku::DekuError;
use solana_nohash_hasher::{IntMap, IntSet};

use crate::error::BackhandError;
use crate::kinds::{InnerKind, Kind};
use crate::traits::block_reader::{BlockReaderVersion, FilesystemReaderFile};
use crate::traits::filesystem::FilesystemReaderTrait;
use crate::traits::types::Compressor;
use crate::v4::filesystem::normalize_squashfs_path;
use crate::v4::reader::{BufReadSeek, SquashfsReaderWithOffset};
use crate::v4::unix_string::OsStrExt;

/// The parts of the image format that are different in each SquashFS version
///
/// [`GenericSquashfs`] uses this to find and decode inodes and directories.
pub trait SquashfsVersion<'b>: Sized {
    type SuperBlock: Clone + core::fmt::Debug;
    type CompressionOptions: Clone + core::fmt::Debug;
    type Inode: Clone + core::fmt::Debug;
    /// A header in a directory listing, with the entries that follow it
    type Dir: Clone + core::fmt::Debug;
    /// A file or directory, which must sort by its path
    type Node: Ord;
    /// Reads the data of files
    type Blocks: BlockReaderVersion<'b, System = Self::FilesystemReader>;
    type FilesystemReader;

    /// Kind to use when the caller does not give one
    const DEFAULT_KIND: InnerKind;

    /// What to do with a directory that is in the tree more than one time
    const REPEATED_DIR: RepeatedDir;

    /// Read superblock and compression options
    fn superblock_and_compression_options<R>(
        reader: &mut R,
        kind: &Kind,
    ) -> Result<(Self::SuperBlock, Option<Self::CompressionOptions>), BackhandError>
    where
        R: BufReadSeek;

    /// Return an error if a table is not in the image, which has a length of `total_length`
    fn check_positions(
        superblock: &Self::SuperBlock,
        total_length: u64,
    ) -> Result<(), BackhandError>;

    fn tables(superblock: &Self::SuperBlock) -> Tables;

    /// Read and decompress the metadata block at the current position of `reader`
    fn read_metadata_block<R>(
        reader: &mut R,
        superblock: &Self::SuperBlock,
        kind: &Kind,
    ) -> Result<Vec<u8>, BackhandError>
    where
        R: BufReadSeek;

    /// Decode the inode at the start of `bytes`
    ///
    /// Return [`DekuError::Incomplete`] if the inode continues after the end of `bytes`.
    fn read_inode(
        bytes: &[u8],
        superblock: &Self::SuperBlock,
        kind: &Kind,
    ) -> Result<Self::Inode, DekuError>;

    fn inode_number(inode: &Self::Inode) -> u32;

    /// Return `None` if `inode` is not a directory
    fn dir_location(inode: &Self::Inode) -> Option<DirLocation>;

    /// Decode the listing of one directory
    fn read_listing(bytes: &[u8], kind: &Kind) -> Vec<Self::Dir>;

    fn entries(dir: &Self::Dir) -> impl Iterator<Item = ListingEntry<'_>>;

    /// Create a filesystem reader that has no nodes. `reader` must have the image at offset 0.
    fn filesystem_reader(
        reader: Box<dyn BufReadSeek + 'b>,
        kind: Kind,
        superblock: &Self::SuperBlock,
        compression_options: Option<Self::CompressionOptions>,
    ) -> Result<Self::FilesystemReader, BackhandError>;

    fn node(
        filesystem: &Self::FilesystemReader,
        path: PathBuf,
        inode: Self::Inode,
    ) -> Result<Self::Node, BackhandError>;

    /// Replace the nodes of `filesystem`. `nodes` must be sorted, and start with the root.
    fn set_nodes(filesystem: &mut Self::FilesystemReader, nodes: Vec<Self::Node>);

    /// Get compressor from superblock
    fn get_compressor(superblock: &Self::SuperBlock) -> Compressor;

    /// Get block size from superblock
    fn get_block_size(superblock: &Self::SuperBlock) -> u32;
}

/// What to do with a directory that is in the tree more than one time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatedDir {
    /// The image is corrupt
    Error,
    /// Give the children only to the first path of the directory
    Skip,
}

/// Positions of the inode and directory tables
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tables {
    pub inode_count: u32,
    pub root_inode: InodeRef,
    /// Position of the inode table in the image
    pub inode_table: u64,
    /// Position of the directory table in the image, which is also the end of the inode table
    pub dir_table: u64,
}

/// Location of an inode in the inode table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeRef {
    /// Position of the metadata block, relative to the start of the inode table
    pub block: u64,
    /// Offset in the decoded metadata block
    pub offset: u16,
}

impl InodeRef {
    /// Decode the 64-bit value that the superblock uses for the root inode
    pub fn from_raw(raw: u64) -> Self {
        Self { block: raw >> 16, offset: raw as u16 }
    }
}

/// Location of the listing of one directory in the directory table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirLocation {
    /// Position of the first metadata block, relative to the start of the directory table
    block: u64,
    /// Offset in the first decoded metadata block
    offset: usize,
    len: usize,
}

impl DirLocation {
    /// `file_size` is the value from the directory inode
    pub fn new(block: u32, offset: u16, file_size: u32) -> Self {
        // The size in the inode includes 3 bytes for `.` and `..`, which are not in the listing
        let len = file_size.saturating_sub(3) as usize;
        Self { block: u64::from(block), offset: usize::from(offset), len }
    }
}

/// One name in a directory
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListingEntry<'a> {
    pub name: &'a [u8],
    pub inode: InodeRef,
}

/// Return the name of a directory entry, or an error if it is not a simple file name
pub(crate) fn dir_entry_name(name: &[u8]) -> Result<&Path, BackhandError> {
    let path = Path::new(OsStr::from_bytes(name));
    let is_root = path.as_os_str() == Component::RootDir.as_os_str();
    if is_root || path.file_name() == Some(path.as_os_str()) {
        Ok(path)
    } else {
        Err(BackhandError::InvalidFilePath)
    }
}

/// Squashfs image that decodes only the inodes and directories on the path that you ask for
///
/// Use this to read the superblock, or a few files from a large image. Decoded metadata blocks
/// stay in memory. To decode everything, call [`Self::into_filesystem_reader`].
///
/// ```rust,no_run
/// # use std::fs::File;
/// # use std::io::{BufReader, Read};
/// # use backhand::{InnerNode, Squashfs};
/// let file = BufReader::new(File::open("image.squashfs").unwrap());
/// let squashfs = Squashfs::from_reader(file).unwrap();
///
/// let node = squashfs.open("/etc/hostname").unwrap();
/// if let InnerNode::File(file) = &node.inner {
///     let mut content = vec![];
///     squashfs.file(file).reader().read_to_end(&mut content).unwrap();
/// }
///
/// for node in squashfs.read_dir("/etc").unwrap() {
///     println!("{}", node.fullpath.display());
/// }
/// ```
pub struct GenericSquashfs<'b, V: SquashfsVersion<'b>> {
    pub superblock: V::SuperBlock,
    /// Compression options that are used for the Compressor located after the Superblock
    pub compression_options: Option<V::CompressionOptions>,
    /// Reads the data of files. It has no nodes.
    filesystem: V::FilesystemReader,
    /// Decoded metadata blocks, by position in the image
    metadata_blocks: Mutex<IntMap<u64, Arc<MetadataBlock>>>,
}

impl<'b, V: SquashfsVersion<'b>> GenericSquashfs<'b, V> {
    /// Read Superblock and Compression Options at current `reader` offset without parsing inodes
    /// and dirs
    ///
    /// Used for unsquashfs (extraction and --stat)
    pub fn superblock_and_compression_options<R>(
        reader: &mut R,
        kind: &Kind,
    ) -> Result<(V::SuperBlock, Option<V::CompressionOptions>), BackhandError>
    where
        R: BufReadSeek,
    {
        V::superblock_and_compression_options(reader, kind)
    }

    /// Open an image that starts at offset `0`, and has the kind [`SquashfsVersion::DEFAULT_KIND`]
    pub fn from_reader<R>(reader: R) -> Result<Self, BackhandError>
    where
        R: BufReadSeek + 'b,
    {
        Self::from_reader_with_offset(reader, 0)
    }

    /// Same as [`Self::from_reader`], but the image starts at `offset` in `reader`
    pub fn from_reader_with_offset<R>(reader: R, offset: u64) -> Result<Self, BackhandError>
    where
        R: BufReadSeek + 'b,
    {
        Self::from_reader_with_offset_and_kind(reader, offset, Kind::from_inner(V::DEFAULT_KIND))
    }

    /// Same as [`Self::from_reader_with_offset`], but with a custom `kind`
    pub fn from_reader_with_offset_and_kind<R>(
        reader: R,
        offset: u64,
        kind: Kind,
    ) -> Result<Self, BackhandError>
    where
        R: BufReadSeek + 'b,
    {
        let mut reader = SquashfsReaderWithOffset::boxed(reader, offset)?;
        let (superblock, compression_options) =
            V::superblock_and_compression_options(&mut reader, &kind)?;
        let total_length = reader.seek(SeekFrom::End(0))?;
        V::check_positions(&superblock, total_length)?;

        let filesystem =
            V::filesystem_reader(reader, kind, &superblock, compression_options.clone())?;
        let squashfs =
            Self { superblock, compression_options, filesystem, metadata_blocks: Mutex::default() };
        // Fail here if the root is corrupt, so that the caller can try a different kind
        squashfs.open("/")?;
        Ok(squashfs)
    }

    /// Find the node at `path`
    ///
    /// Return [`BackhandError::FileNotFound`] if there is no such node. This does not follow
    /// symlinks, even if one is in the middle of `path`.
    pub fn open<P>(&self, path: P) -> Result<V::Node, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let inode = self.find_inode(&path)?;
        V::node(&self.filesystem, path, inode)
    }

    /// Decode the inode at `path`, which has fields that are not in a node, such as link counts
    ///
    /// The errors are the same as for [`Self::open`].
    pub fn inode<P>(&self, path: P) -> Result<V::Inode, BackhandError>
    where
        P: AsRef<Path>,
    {
        self.find_inode(&normalize_squashfs_path(path.as_ref())?)
    }

    /// Read the nodes in the directory at `path`, in the order of their names
    ///
    /// Return [`BackhandError::UnexpectedInode`] if the node at `path` is not a directory. The
    /// other errors are the same as for [`Self::open`].
    pub fn read_dir<P>(&self, path: P) -> Result<Vec<V::Node>, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let dir_inode = self.find_inode(&path)?;
        let location = V::dir_location(&dir_inode).ok_or(BackhandError::UnexpectedInode)?;

        let children = self.children(&path, location)?;
        children.into_iter().map(|(path, inode)| V::node(&self.filesystem, path, inode)).collect()
    }

    /// Convert into a filesystem reader that has all nodes of the image
    pub fn into_filesystem_reader(self) -> Result<V::FilesystemReader, BackhandError> {
        self.into_subtree("/")
    }

    /// Convert into a filesystem reader that has only the node at `path`, the directories above
    /// it, and all nodes below it
    ///
    /// The errors are the same as for [`Self::open`].
    pub fn into_subtree<P>(mut self, path: P) -> Result<V::FilesystemReader, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let is_full_tree = path.parent().is_none();
        let mut nodes = vec![];
        for parent in path.ancestors().skip(1) {
            nodes.push(self.open(parent)?);
        }

        // A corrupt image can have a directory that contains itself
        let mut visited_dirs = IntSet::default();
        let mut inode_numbers = IntSet::default();
        let inode = self.find_inode(&path)?;
        let mut pending = vec![(path, inode)];
        while let Some((path, inode)) = pending.pop() {
            let inode_number = V::inode_number(&inode);
            inode_numbers.insert(inode_number);
            if let Some(location) = V::dir_location(&inode) {
                if visited_dirs.insert(inode_number) {
                    // The last item is next, so this visits the nodes in the order of their paths
                    pending.extend(self.children(&path, location)?.into_iter().rev());
                } else {
                    match V::REPEATED_DIR {
                        RepeatedDir::Skip => {}
                        RepeatedDir::Error => {
                            error!(
                                "the image is corrupt: more than one path uses directory inode {inode_number}"
                            );
                            return Err(BackhandError::UnexpectedInode);
                        }
                    }
                }
            }
            nodes.push(V::node(&self.filesystem, path, inode)?);
        }

        let inode_count = V::tables(&self.superblock).inode_count;
        if is_full_tree && inode_numbers.len() != inode_count as usize {
            error!(
                "the image is corrupt: it has {} inodes, but the superblock gives {inode_count}",
                inode_numbers.len()
            );
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        nodes.sort();
        V::set_nodes(&mut self.filesystem, nodes);
        Ok(self.filesystem)
    }

    /// Return a handle to read the data of `file`
    pub fn file<'a>(
        &'a self,
        file: &'a <V::Blocks as BlockReaderVersion<'b>>::File,
    ) -> FilesystemReaderFile<'a, 'b, V::Blocks> {
        FilesystemReaderFile::new(&self.filesystem, file)
    }

    /// Get the compressor for this squashfs
    pub fn compressor(&self) -> Compressor {
        V::get_compressor(&self.superblock)
    }

    /// Get the block size for this squashfs
    pub fn block_size(&self) -> u32 {
        V::get_block_size(&self.superblock)
    }

    /// Go from the root to the inode at `path`, which must be normalized
    fn find_inode(&self, path: &Path) -> Result<V::Inode, BackhandError> {
        let mut inode = self.read_inode(V::tables(&self.superblock).root_inode)?;
        for component in path.components() {
            if let Component::Normal(name) = component {
                let location = V::dir_location(&inode).ok_or(BackhandError::FileNotFound)?;
                inode = self.read_inode(self.find_entry(location, name)?)?;
            }
        }
        Ok(inode)
    }

    fn find_entry(&self, location: DirLocation, name: &OsStr) -> Result<InodeRef, BackhandError> {
        self.listing(location)?
            .iter()
            .flat_map(V::entries)
            .find(|entry| entry.name == name.as_bytes())
            .map(|entry| entry.inode)
            .ok_or(BackhandError::FileNotFound)
    }

    /// Read the path and the inode of each entry in the directory at `path`
    fn children(
        &self,
        path: &Path,
        location: DirLocation,
    ) -> Result<Vec<(PathBuf, V::Inode)>, BackhandError> {
        self.listing(location)?
            .iter()
            .flat_map(V::entries)
            .map(|entry| {
                Ok((path.join(dir_entry_name(entry.name)?), self.read_inode(entry.inode)?))
            })
            .collect()
    }

    fn read_inode(&self, inode_ref: InodeRef) -> Result<V::Inode, BackhandError> {
        let Tables { inode_table, dir_table, .. } = V::tables(&self.superblock);
        let first_block = self.metadata_block(inode_table + inode_ref.block)?;
        let first_bytes = first_block
            .bytes
            .get(usize::from(inode_ref.offset)..)
            .ok_or(BackhandError::CorruptedOrInvalidSquashfs)?;
        let mut bytes = Cow::Borrowed(first_bytes);
        let mut position = first_block.next;
        // The length of an inode is known only after it is decoded, and an inode can continue in
        // the blocks that follow. Double the count each time, so that a file with many data
        // blocks does not make this slow.
        let mut block_count = 1;
        loop {
            match V::read_inode(&bytes, &self.superblock, self.kind()) {
                Err(DekuError::Incomplete(_)) if position < dir_table => {}
                inode => return Ok(inode?),
            }

            for _ in 0..block_count {
                if position >= dir_table {
                    break;
                }
                let block = self.metadata_block(position)?;
                bytes.to_mut().extend_from_slice(&block.bytes);
                position = block.next;
            }
            block_count *= 2;
        }
    }

    fn listing(&self, location: DirLocation) -> Result<Vec<V::Dir>, BackhandError> {
        // The position of an empty directory can be after the last block
        if location.len == 0 {
            return Ok(vec![]);
        }
        let end = location.offset.saturating_add(location.len);
        let dir_table = V::tables(&self.superblock).dir_table;
        let first_block = self.metadata_block(dir_table + location.block)?;
        let mut bytes = Cow::Borrowed(&first_block.bytes);
        let mut position = first_block.next;
        while bytes.len() < end {
            let block = self.metadata_block(position)?;
            bytes.to_mut().extend_from_slice(&block.bytes);
            position = block.next;
        }
        Ok(V::read_listing(&bytes[location.offset..end], self.kind()))
    }

    fn metadata_block(&self, position: u64) -> Result<Arc<MetadataBlock>, BackhandError> {
        let mut blocks = self.metadata_blocks.lock().map_err(|_| BackhandError::MutexPoisoned)?;
        let entry = match blocks.entry(position) {
            Entry::Occupied(block) => return Ok(Arc::clone(block.get())),
            Entry::Vacant(entry) => entry,
        };
        let mut reader =
            V::Blocks::reader(&self.filesystem).lock().map_err(|_| BackhandError::MutexPoisoned)?;
        reader.seek(SeekFrom::Start(position))?;
        let bytes = V::read_metadata_block(&mut *reader, &self.superblock, self.kind())?;
        let next = reader.stream_position()?;
        Ok(Arc::clone(entry.insert(Arc::new(MetadataBlock { bytes, next }))))
    }

    fn kind(&self) -> &Kind {
        V::Blocks::kind(&self.filesystem)
    }
}

/// Decoded metadata block
struct MetadataBlock {
    bytes: Vec<u8>,
    /// Position in the image of the block that follows
    next: u64,
}

/// Read all nodes of a v3 or v4 image. `kind` gives the version.
pub fn create_squashfs_from_kind<'b, R>(
    reader: R,
    offset: u64,
    kind: Kind,
) -> Result<Box<dyn FilesystemReaderTrait + 'b>, BackhandError>
where
    R: BufReadSeek + 'b,
{
    create_subtree_from_kind(reader, offset, kind, "/")
}

/// Same as [`create_squashfs_from_kind`], but only for the nodes that
/// [`GenericSquashfs::into_subtree`] gives for `path`
pub fn create_subtree_from_kind<'b, R, P>(
    reader: R,
    offset: u64,
    kind: Kind,
    path: P,
) -> Result<Box<dyn FilesystemReaderTrait + 'b>, BackhandError>
where
    R: BufReadSeek + 'b,
    P: AsRef<Path>,
{
    let (major, minor) = (kind.version_major(), kind.version_minor());
    match (major, minor) {
        #[cfg(feature = "v3")]
        (3, 0) | (3, 1) => {
            let squashfs = crate::v3::squashfs::Squashfs::from_reader_with_offset_and_kind(
                reader, offset, kind,
            )?;
            Ok(Box::new(squashfs.into_subtree(path)?))
        }
        #[cfg(not(feature = "v3"))]
        (3, 0) | (3, 1) => Err(BackhandError::UnsupportedSquashfsVersion(3, 0)),
        (4, 0) => {
            let squashfs = crate::v4::squashfs::Squashfs::from_reader_with_offset_and_kind(
                reader, offset, kind,
            )?;
            Ok(Box::new(squashfs.into_subtree(path)?))
        }
        _ => Err(BackhandError::UnsupportedSquashfsVersion(major, minor)),
    }
}
