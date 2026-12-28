//! Read from on-disk image

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use deku::prelude::*;

use crate::error::BackhandError;
use crate::kinds::{InnerKind, Kind, LE_V4_0};
use crate::traits::squashfs::{
    DirLocation, GenericSquashfs, InodeRef, ListingEntry, RepeatedDir, SquashfsVersion, Tables,
};
use crate::traits::types;
use crate::v4::compressor::{CompressionOptions, Compressor};
use crate::v4::dir::Dir;
use crate::v4::filesystem::node::{Node, NodeHeader, Nodes, SquashfsFileReader};
use crate::v4::filesystem::reader::{FilesystemReader, V4Blocks};
use crate::v4::inode::{Inode, InodeInner};
use crate::v4::metadata;
use crate::v4::reader::{BufReadSeek, SquashFsReader};

/// 128KiB
pub const DEFAULT_BLOCK_SIZE: u32 = 0x20000;

/// 4KiB
pub const DEFAULT_PAD_LEN: u32 = 0x1000;

/// log2 of 128KiB
const DEFAULT_BLOCK_LOG: u16 = 0x11;

/// 1MiB
pub const MAX_BLOCK_SIZE: u32 = 0x10_0000;

/// 4KiB
pub const MIN_BLOCK_SIZE: u32 = 0x1000;

/// Contains important information about the archive, including the locations of other sections
#[derive(Debug, Copy, Clone, DekuRead, DekuWrite, DekuSize, PartialEq, Eq)]
#[deku(
    endian = "ctx_type_endian",
    ctx = "ctx_magic: [u8; 4], ctx_version_major: u16, ctx_version_minor: u16, ctx_type_endian: deku::ctx::Endian"
)]
pub struct SuperBlock {
    /// Must be set to 0x73717368 ("hsqs" on disk).
    #[deku(assert_eq = "ctx_magic")]
    pub magic: [u8; 4],
    /// The number of inodes stored in the archive.
    pub inode_count: u32,
    /// Last modification time of the archive. Count seconds since 00:00, Jan 1st 1970 UTC (not counting leap seconds).
    /// This is unsigned, so it expires in the year 2106 (as opposed to 2038).
    pub mod_time: u32,
    /// The size of a data block in bytes. Must be a power of two between 4096 (4k) and 1048576 (1 MiB).
    pub block_size: u32,
    /// The number of entries in the fragment table.
    pub frag_count: u32,
    /// Compressor used for data
    pub compressor: Compressor,
    /// The log2 of the block size. If the two fields do not agree, the archive is considered corrupted.
    pub block_log: u16,
    /// Bit wise OR of the flag bits
    pub flags: u16,
    /// The number of entries in the ID lookup table.
    pub id_count: u16,
    #[deku(assert_eq = "ctx_version_major")]
    /// Major version of the format. Must be set to 4.
    pub version_major: u16,
    #[deku(assert_eq = "ctx_version_minor")]
    /// Minor version of the format. Must be set to 0.
    pub version_minor: u16,
    /// A reference to the inode of the root directory.
    pub root_inode: u64,
    /// The number of bytes used by the archive.
    /// Because SquashFS archives must be padded to a multiple of the underlying device block size, this can be less than the actual file size.
    pub bytes_used: u64,
    pub id_table: u64,
    //TODO: add read into Squashfs
    pub xattr_table: u64,
    pub inode_table: u64,
    pub dir_table: u64,
    pub frag_table: u64,
    //TODO: add read into Squashfs
    pub export_table: u64,
}

pub const NOT_SET: u64 = 0xffff_ffff_ffff_ffff;

impl SuperBlock {
    /// Return an error if the image or one of its tables is after `total_length`
    pub(crate) fn check_positions(&self, total_length: u64) -> Result<(), BackhandError> {
        if self.bytes_used > total_length {
            error!("corrupted or invalid bytes_used");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        // check required fields
        if self.id_table > total_length {
            error!("corrupted or invalid id_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if self.inode_table > total_length {
            error!("corrupted or invalid inode_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if self.dir_table > total_length {
            error!("corrupted or invalid dir_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        // check optional fields
        if self.xattr_table != NOT_SET && self.xattr_table > total_length {
            error!("corrupted or invalid xattr_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if self.frag_table != NOT_SET && self.frag_table > total_length {
            error!("corrupted or invalid frag_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if self.export_table != NOT_SET && self.export_table > total_length {
            error!("corrupted or invalid export_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        Ok(())
    }

    /// flag value
    pub fn inodes_uncompressed(&self) -> bool {
        self.flags & Flags::InodesStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn data_block_stored_uncompressed(&self) -> bool {
        self.flags & Flags::DataBlockStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn fragments_stored_uncompressed(&self) -> bool {
        self.flags & Flags::FragmentsStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn fragments_are_not_used(&self) -> bool {
        self.flags & Flags::FragmentsAreNotUsed as u16 != 0
    }

    /// flag value
    pub fn fragments_are_always_generated(&self) -> bool {
        self.flags & Flags::FragmentsAreAlwaysGenerated as u16 != 0
    }

    /// flag value
    pub fn data_has_been_deduplicated(&self) -> bool {
        self.flags & Flags::DataHasBeenDeduplicated as u16 != 0
    }

    /// flag value
    pub fn nfs_export_table_exists(&self) -> bool {
        self.flags & Flags::NFSExportTableExists as u16 != 0
    }

    /// flag value
    pub fn xattrs_are_stored_uncompressed(&self) -> bool {
        self.flags & Flags::XattrsAreStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn no_xattrs_in_archive(&self) -> bool {
        self.flags & Flags::NoXattrsInArchive as u16 != 0
    }

    /// flag value
    pub fn compressor_options_are_present(&self) -> bool {
        self.flags & Flags::CompressorOptionsArePresent as u16 != 0
    }
}

impl SuperBlock {
    pub const SIZE: usize = Self::SIZE_BYTES.unwrap();

    pub fn new(compressor: Compressor, kind: Kind) -> Self {
        Self {
            magic: kind.inner.magic,
            inode_count: 0,
            mod_time: 0,
            block_size: DEFAULT_BLOCK_SIZE,
            frag_count: 0,
            compressor,
            block_log: DEFAULT_BLOCK_LOG,
            flags: 0,
            id_count: 0,
            version_major: kind.inner.version_major,
            version_minor: kind.inner.version_minor,
            root_inode: 0,
            bytes_used: 0,
            id_table: 0,
            xattr_table: NOT_SET,
            inode_table: 0,
            dir_table: 0,
            frag_table: NOT_SET,
            export_table: NOT_SET,
        }
    }
}

#[rustfmt::skip]
#[allow(dead_code)]
#[derive(Debug, Copy, Clone)]
pub enum Flags {
    InodesStoredUncompressed    = 0b0000_0000_0000_0001,
    DataBlockStoredUncompressed = 0b0000_0000_0000_0010,
    Unused                      = 0b0000_0000_0000_0100,
    FragmentsStoredUncompressed = 0b0000_0000_0000_1000,
    FragmentsAreNotUsed         = 0b0000_0000_0001_0000,
    FragmentsAreAlwaysGenerated = 0b0000_0000_0010_0000,
    DataHasBeenDeduplicated     = 0b0000_0000_0100_0000,
    NFSExportTableExists        = 0b0000_0000_1000_0000,
    XattrsAreStoredUncompressed = 0b0000_0001_0000_0000,
    NoXattrsInArchive           = 0b0000_0010_0000_0000,
    CompressorOptionsArePresent = 0b0000_0100_0000_0000,
}

pub use crate::traits::block_reader::Cache;

/// SquashFS v4 image. See [`GenericSquashfs`].
pub type Squashfs<'b> = GenericSquashfs<'b, V4>;

/// Decodes the SquashFS v4 format for [`GenericSquashfs`]
pub struct V4;

impl<'b> SquashfsVersion<'b> for V4 {
    type SuperBlock = SuperBlock;
    type CompressionOptions = CompressionOptions;
    type Inode = Inode;
    type Dir = Dir;
    type Node = Node<SquashfsFileReader>;
    type Blocks = V4Blocks;
    type FilesystemReader = FilesystemReader<'b>;

    const DEFAULT_KIND: InnerKind = LE_V4_0;
    const REPEATED_DIR: RepeatedDir = RepeatedDir::Error;

    fn superblock_and_compression_options<R>(
        reader: &mut R,
        kind: &Kind,
    ) -> Result<(SuperBlock, Option<CompressionOptions>), BackhandError>
    where
        R: BufReadSeek,
    {
        // Parse SuperBlock
        let mut container = Reader::new(&mut *reader);
        let superblock = SuperBlock::from_reader_with_ctx(
            &mut container,
            (
                kind.inner.magic,
                kind.inner.version_major,
                kind.inner.version_minor,
                kind.inner.type_endian,
            ),
        )?;

        let block_size = superblock.block_size;
        let power_of_two = block_size != 0 && (block_size & (block_size - 1)) == 0;
        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) || !power_of_two {
            error!("block_size({:#02x}) invalid", superblock.block_size);
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        if superblock.block_size.ilog2() != superblock.block_log as u32 {
            error!("block size.log2() != block_log");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        // Parse Compression Options, if any
        info!("Reading Compression options");
        let compression_options = if superblock.compressor != Compressor::Uncompressed
            && superblock.compressor_options_are_present()
        {
            let mut bytes = metadata::read_block(reader, &superblock, kind)?;
            let mut cursor = Cursor::new(&mut bytes);
            let mut reader = Reader::new(&mut cursor);
            // data -> compression options
            match CompressionOptions::from_reader_with_ctx(
                &mut reader,
                (kind.inner.type_endian, superblock.compressor),
            ) {
                Ok(co) => {
                    if !reader.try_end()? {
                        error!("invalid compression, not all bytes read");
                        None
                    } else {
                        Some(co)
                    }
                }
                Err(e) => {
                    error!("invalid compression options: {:?}, not using", e);
                    None
                }
            }
        } else {
            None
        };
        info!("compression_options: {compression_options:02x?}");

        Ok((superblock, compression_options))
    }

    fn check_positions(superblock: &SuperBlock, total_length: u64) -> Result<(), BackhandError> {
        superblock.check_positions(total_length)
    }

    fn tables(superblock: &SuperBlock) -> Tables {
        Tables {
            inode_count: superblock.inode_count,
            root_inode: InodeRef::from_raw(superblock.root_inode),
            inode_table: superblock.inode_table,
            dir_table: superblock.dir_table,
        }
    }

    fn read_metadata_block<R>(
        reader: &mut R,
        superblock: &SuperBlock,
        kind: &Kind,
    ) -> Result<Vec<u8>, BackhandError>
    where
        R: BufReadSeek,
    {
        metadata::read_block(reader, superblock, kind)
    }

    fn read_inode(bytes: &[u8], superblock: &SuperBlock, kind: &Kind) -> Result<Inode, DekuError> {
        Inode::from_reader_with_ctx(
            &mut Reader::new(&mut Cursor::new(bytes)),
            (
                superblock.bytes_used,
                superblock.block_size,
                superblock.block_log,
                kind.inner.type_endian,
            ),
        )
    }

    fn inode_number(inode: &Inode) -> u32 {
        inode.header.inode_number
    }

    fn dir_location(inode: &Inode) -> Option<DirLocation> {
        match &inode.inner {
            InodeInner::BasicDirectory(dir) => {
                Some(DirLocation::new(dir.block_index, dir.block_offset, dir.file_size.into()))
            }
            InodeInner::ExtendedDirectory(dir) => {
                Some(DirLocation::new(dir.block_index, dir.block_offset, dir.file_size))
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
            | InodeInner::ExtendedSocket(_) => None,
        }
    }

    fn read_listing(bytes: &[u8], kind: &Kind) -> Vec<Dir> {
        Dir::read_listing(bytes, kind.inner.type_endian)
    }

    fn entries(dir: &Dir) -> impl Iterator<Item = ListingEntry<'_>> {
        dir.dir_entries.iter().map(|entry| ListingEntry {
            name: &entry.name,
            inode: InodeRef { block: dir.start.into(), offset: entry.offset },
        })
    }

    fn filesystem_reader(
        mut reader: Box<dyn BufReadSeek + 'b>,
        kind: Kind,
        superblock: &SuperBlock,
        compression_options: Option<CompressionOptions>,
    ) -> Result<FilesystemReader<'b>, BackhandError> {
        let fragments = reader.fragments(superblock, &kind)?;
        let id_table = reader.id(superblock, &kind)?;
        Ok(FilesystemReader {
            kind,
            block_size: superblock.block_size,
            block_log: superblock.block_log,
            compressor: Some(superblock.compressor.into()),
            compression_options,
            mod_time: superblock.mod_time,
            id_table,
            fragments,
            root: Nodes { nodes: vec![] },
            reader: Mutex::new(reader),
            cache: RwLock::default(),
            no_duplicate_files: superblock.data_has_been_deduplicated(),
        })
    }

    fn node(
        filesystem: &FilesystemReader<'b>,
        path: PathBuf,
        inode: Inode,
    ) -> Result<Self::Node, BackhandError> {
        let header = NodeHeader::from_inode(inode.header, &filesystem.id_table)?;
        let mut node = Node::new(path, header, inode.inner.into());
        node.inode_number = Some(inode.header.inode_number);
        Ok(node)
    }

    fn set_nodes(filesystem: &mut FilesystemReader<'b>, nodes: Vec<Self::Node>) {
        filesystem.root = Nodes { nodes };
    }

    fn get_compressor(superblock: &SuperBlock) -> types::Compressor {
        superblock.compressor.into()
    }

    fn get_block_size(superblock: &SuperBlock) -> u32 {
        superblock.block_size
    }
}
