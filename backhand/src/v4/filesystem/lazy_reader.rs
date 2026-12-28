//! Read single files and directories, without a read of the full inode and directory tables

use no_std_io2::io::Seek;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::io::{Cursor, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use deku::prelude::*;
use solana_nohash_hasher::{IntMap, IntSet};

use crate::error::BackhandError;
use crate::kinds::{Kind, LE_V4_0};
use crate::traits::block_reader::Cache;
use crate::v4::compressor::CompressionOptions;
use crate::v4::dir::{Dir, DirEntry};
use crate::v4::filesystem::node::Nodes;
use crate::v4::filesystem::normalize_squashfs_path;
use crate::v4::fragment::Fragment;
use crate::v4::id::Id;
use crate::v4::inode::{Inode, InodeInner};
use crate::v4::metadata;
use crate::v4::reader::{BufReadSeek, SquashFsReader, SquashfsReaderWithOffset};
use crate::v4::squashfs::SuperBlock;
use crate::v4::unix_string::OsStrExt;
use crate::{
    FilesystemReader, FilesystemReaderFile, Node, NodeHeader, Squashfs, SquashfsFileReader,
};

/// Reader that decodes only the inodes and directories on the path that you ask for
///
/// [`FilesystemReader`] decodes all inodes and directories when it opens an image. Use this type
/// to read a few files from a large image. Each decoded metadata block stays in memory, so that a
/// later lookup does not decode it again.
///
/// ```rust,no_run
/// # use std::fs::File;
/// # use std::io::{BufReader, Read};
/// # use backhand::{InnerNode, LazyFilesystemReader};
/// let file = BufReader::new(File::open("image.squashfs").unwrap());
/// let filesystem = LazyFilesystemReader::from_reader(file).unwrap();
///
/// let node = filesystem.open("/etc/hostname").unwrap();
/// if let InnerNode::File(file) = &node.inner {
///     let mut content = vec![];
///     filesystem.file(file).reader().read_to_end(&mut content).unwrap();
/// }
///
/// for node in filesystem.read_dir("/etc").unwrap() {
///     println!("{}", node.fullpath.display());
/// }
/// ```
pub struct LazyFilesystemReader<'b> {
    /// Reads the data of files. Its only node is the root.
    filesystem: FilesystemReader<'b>,
    superblock: SuperBlock,
    root_inode: Inode,
    /// Decoded metadata blocks, by position in the image
    metadata_blocks: Mutex<IntMap<u64, Arc<MetadataBlock>>>,
}

impl<'b> LazyFilesystemReader<'b> {
    /// Open an image of the default kind [`crate::kind::LE_V4_0`], which starts at offset `0`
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
        Self::from_reader_with_offset_and_kind(reader, offset, Kind::from_inner(LE_V4_0))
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
            Squashfs::superblock_and_compression_options(&mut reader, &kind)?;
        let total_length = reader.seek(SeekFrom::End(0))?;
        superblock.check_positions(total_length)?;

        let fragments = reader.fragments(&superblock, &kind)?.map(|(_, table)| table);
        let (_, id_table) = reader.id(&superblock, &kind)?;

        let root_inode = InodeRef::root(&superblock).read(&superblock, &kind, |position| {
            Ok(Arc::new(MetadataBlock::read(&mut reader, position, &superblock, &kind)?))
        })?;

        Self::new(kind, superblock, compression_options, root_inode, fragments, id_table, reader)
    }

    /// `reader` must have the image at offset 0
    pub(crate) fn new(
        kind: Kind,
        superblock: SuperBlock,
        compression_options: Option<CompressionOptions>,
        root_inode: Inode,
        fragments: Option<Vec<Fragment>>,
        id_table: Vec<Id>,
        reader: Box<dyn BufReadSeek + 'b>,
    ) -> Result<Self, BackhandError> {
        let root_header = NodeHeader::from_inode(root_inode.header, &id_table)?;
        let filesystem = FilesystemReader {
            kind,
            block_size: superblock.block_size,
            block_log: superblock.block_log,
            compressor: Some(superblock.compressor.into()),
            compression_options,
            mod_time: superblock.mod_time,
            id_table,
            fragments,
            root: Nodes::new_root(root_header),
            reader: Mutex::new(reader),
            cache: RwLock::new(Cache::default()),
            no_duplicate_files: superblock.data_has_been_deduplicated(),
        };
        Ok(Self { filesystem, superblock, root_inode, metadata_blocks: Mutex::default() })
    }

    /// Find the node at `path`
    ///
    /// Return [`BackhandError::FileNotFound`] if there is no such node. This does not follow
    /// symlinks, also if one is in the middle of `path`.
    pub fn open<P>(&self, path: P) -> Result<Node<SquashfsFileReader>, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let inode = self.find_inode(&path)?;
        self.node(path, inode)
    }

    /// Read the nodes in the directory at `path`, in the order of their names
    ///
    /// Return [`BackhandError::UnexpectedInode`] if the node at `path` is not a directory. The
    /// other errors are the same as for [`Self::open`].
    pub fn read_dir<P>(&self, path: P) -> Result<Vec<Node<SquashfsFileReader>>, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let dir_inode = self.find_inode(&path)?;
        let location = DirLocation::new(&dir_inode).ok_or(BackhandError::UnexpectedInode)?;

        let children = self.children(&path, location)?;
        children.into_iter().map(|(path, inode)| self.node(path, inode)).collect()
    }

    /// Convert into a [`FilesystemReader`] that has only the node at `path`, the directories
    /// above it, and all nodes below it
    ///
    /// The errors are the same as for [`Self::open`].
    pub fn into_subtree<P>(mut self, path: P) -> Result<FilesystemReader<'b>, BackhandError>
    where
        P: AsRef<Path>,
    {
        let path = normalize_squashfs_path(path.as_ref())?;
        let mut nodes = vec![];
        for parent in path.ancestors().skip(1) {
            nodes.push(self.open(parent)?);
        }

        // A corrupt image can have a directory that contains itself
        let mut visited_dirs = IntSet::default();
        let inode = self.find_inode(&path)?;
        let mut pending = vec![(path, inode)];
        while let Some((path, inode)) = pending.pop() {
            if let Some(location) = DirLocation::new(&inode) {
                if !visited_dirs.insert(inode.header.inode_number) {
                    error!("directory inode {} is used two times", inode.header.inode_number);
                    return Err(BackhandError::UnexpectedInode);
                }
                // The last item is next, so this visits the nodes in the order of their paths
                pending.extend(self.children(&path, location)?.into_iter().rev());
            }
            nodes.push(self.node(path, inode)?);
        }

        nodes.sort();
        self.filesystem.root = Nodes { nodes };
        Ok(self.filesystem)
    }

    /// Convert into a [`FilesystemReader`] that has all nodes of the image
    pub(crate) fn into_filesystem_reader(self) -> Result<FilesystemReader<'b>, BackhandError> {
        let expected_count = self.superblock.inode_count as usize;
        let filesystem = self.into_subtree("/")?;
        let inode_numbers: IntSet<u32> =
            filesystem.files().filter_map(|node| node.inode_number).collect();
        if inode_numbers.len() != expected_count {
            error!("inodes {} != superblock.inode_count {expected_count}", inode_numbers.len());
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        Ok(filesystem)
    }

    /// Return a file handler for this file
    pub fn file<'a>(&'a self, file: &'a SquashfsFileReader) -> FilesystemReaderFile<'a, 'b> {
        self.filesystem.file(file)
    }

    /// Go from the root to the inode at `path`, which must be normalized
    fn find_inode(&self, path: &Path) -> Result<Inode, BackhandError> {
        let mut inode = self.root_inode.clone();
        for component in path.components() {
            if let Component::Normal(name) = component {
                let location = DirLocation::new(&inode).ok_or(BackhandError::FileNotFound)?;
                inode = self.inode(self.find_entry(location, name)?)?;
            }
        }
        Ok(inode)
    }

    fn find_entry(&self, location: DirLocation, name: &OsStr) -> Result<InodeRef, BackhandError> {
        self.listing(location)?
            .iter()
            .find_map(|dir| {
                let entry = dir.dir_entries.iter().find(|entry| entry.name == name.as_bytes())?;
                Some(InodeRef::new(dir, entry))
            })
            .ok_or(BackhandError::FileNotFound)
    }

    /// Read the path and the inode of each entry in the directory at `path`
    fn children(
        &self,
        path: &Path,
        location: DirLocation,
    ) -> Result<Vec<(PathBuf, Inode)>, BackhandError> {
        let mut children = vec![];
        for dir in self.listing(location)? {
            for entry in &dir.dir_entries {
                let inode = self.inode(InodeRef::new(&dir, entry))?;
                children.push((path.join(entry.name()?), inode));
            }
        }
        Ok(children)
    }

    fn node(&self, path: PathBuf, inode: Inode) -> Result<Node<SquashfsFileReader>, BackhandError> {
        let header = NodeHeader::from_inode(inode.header, &self.filesystem.id_table)?;
        let mut node = Node::new(path, header, inode.inner.into());
        node.inode_number = Some(inode.header.inode_number);
        Ok(node)
    }

    fn inode(&self, inode_ref: InodeRef) -> Result<Inode, BackhandError> {
        inode_ref
            .read(&self.superblock, &self.filesystem.kind, |position| self.metadata_block(position))
    }

    fn listing(&self, location: DirLocation) -> Result<Vec<Dir>, BackhandError> {
        // The position of an empty directory can be after the last block
        if location.len == 0 {
            return Ok(vec![]);
        }
        let end = location.offset.saturating_add(location.len);
        let first_block = self.metadata_block(self.superblock.dir_table + location.block)?;
        let mut bytes = Cow::Borrowed(&first_block.bytes);
        let mut position = first_block.next;
        while bytes.len() < end {
            let block = self.metadata_block(position)?;
            bytes.to_mut().extend_from_slice(&block.bytes);
            position = block.next;
        }
        Ok(Dir::read_listing(&bytes[location.offset..end], self.filesystem.kind.inner.type_endian))
    }

    fn metadata_block(&self, position: u64) -> Result<Arc<MetadataBlock>, BackhandError> {
        let mut blocks = self.metadata_blocks.lock().map_err(|_| BackhandError::MutexPoisoned)?;
        let entry = match blocks.entry(position) {
            Entry::Occupied(block) => return Ok(Arc::clone(block.get())),
            Entry::Vacant(entry) => entry,
        };
        let mut reader = self.filesystem.reader.lock().map_err(|_| BackhandError::MutexPoisoned)?;
        let block =
            MetadataBlock::read(&mut *reader, position, &self.superblock, &self.filesystem.kind)?;
        Ok(Arc::clone(entry.insert(Arc::new(block))))
    }
}

/// Decoded metadata block
struct MetadataBlock {
    bytes: Vec<u8>,
    /// Position in the image of the block that follows
    next: u64,
}

impl MetadataBlock {
    fn read<R: BufReadSeek>(
        reader: &mut R,
        position: u64,
        superblock: &SuperBlock,
        kind: &Kind,
    ) -> Result<Self, BackhandError> {
        reader.seek(SeekFrom::Start(position))?;
        let bytes = metadata::read_block(reader, superblock, kind)?;
        let next = reader.stream_position()?;
        Ok(Self { bytes, next })
    }
}

/// Location of an inode in the inode table
#[derive(Clone, Copy)]
struct InodeRef {
    /// Position of the metadata block, relative to the start of the inode table
    block: u64,
    /// Offset in the decoded metadata block
    offset: usize,
}

impl InodeRef {
    fn new(dir: &Dir, entry: &DirEntry) -> Self {
        Self { block: u64::from(dir.start), offset: usize::from(entry.offset) }
    }

    fn root(superblock: &SuperBlock) -> Self {
        let block = superblock.root_inode >> 16;
        Self { block, offset: (superblock.root_inode & 0xffff) as usize }
    }

    /// Read the inode from the metadata blocks that `metadata_block` returns for a position
    fn read<F>(
        self,
        superblock: &SuperBlock,
        kind: &Kind,
        mut metadata_block: F,
    ) -> Result<Inode, BackhandError>
    where
        F: FnMut(u64) -> Result<Arc<MetadataBlock>, BackhandError>,
    {
        let first_block = metadata_block(superblock.inode_table + self.block)?;
        let first_bytes = first_block
            .bytes
            .get(self.offset..)
            .ok_or(BackhandError::CorruptedOrInvalidSquashfs)?;
        let mut bytes = Cow::Borrowed(first_bytes);
        let mut position = first_block.next;
        // The length of an inode is known only after it is decoded, and an inode can continue in
        // the blocks that follow. Double the count each time, so that a file with many data
        // blocks does not make this slow.
        let mut block_count = 1;
        loop {
            let mut cursor = Cursor::new(&bytes);
            let inode = Inode::from_reader_with_ctx(
                &mut Reader::new(&mut cursor),
                (
                    superblock.bytes_used,
                    superblock.block_size,
                    superblock.block_log,
                    kind.inner.type_endian,
                ),
            );
            match inode {
                Err(DekuError::Incomplete(_)) if position < superblock.dir_table => {}
                inode => return Ok(inode?),
            }

            for _ in 0..block_count {
                if position >= superblock.dir_table {
                    break;
                }
                let block = metadata_block(position)?;
                bytes.to_mut().extend_from_slice(&block.bytes);
                position = block.next;
            }
            block_count *= 2;
        }
    }
}

/// Location of the listing of one directory in the directory table
#[derive(Clone, Copy)]
struct DirLocation {
    /// Position of the first metadata block, relative to the start of the directory table
    block: u64,
    /// Offset in the first decoded metadata block
    offset: usize,
    len: usize,
}

impl DirLocation {
    /// Return `None` if `inode` is not a directory
    fn new(inode: &Inode) -> Option<Self> {
        let (block, offset, file_size) = match &inode.inner {
            InodeInner::BasicDirectory(dir) => {
                (dir.block_index, dir.block_offset, u32::from(dir.file_size))
            }
            InodeInner::ExtendedDirectory(dir) => {
                (dir.block_index, dir.block_offset, dir.file_size)
            }
            InodeInner::BasicFile(_)
            | InodeInner::BasicSymlink(_)
            | InodeInner::BasicBlockDevice(_)
            | InodeInner::BasicCharacterDevice(_)
            | InodeInner::BasicNamedPipe(_)
            | InodeInner::BasicSocket(_)
            | InodeInner::ExtendedFile(_)
            | InodeInner::ExtendedSymlink(_)
            | InodeInner::ExtendedBlockDevice(_)
            | InodeInner::ExtendedCharacterDevice(_)
            | InodeInner::ExtendedNamedPipe(_)
            | InodeInner::ExtendedSocket(_) => return None,
        };
        // The size in the inode includes 3 bytes for `.` and `..`, which are not in the listing
        let len = file_size.saturating_sub(3) as usize;
        Some(Self { block: u64::from(block), offset: usize::from(offset), len })
    }
}
