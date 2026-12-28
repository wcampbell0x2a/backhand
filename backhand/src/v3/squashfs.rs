//! Read from on-disk image

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Mutex, RwLock};

use deku::prelude::*;

use crate::Flags;
use crate::error::BackhandError;
use crate::kinds::{InnerKind, Kind, LE_V3_0};
use crate::traits::squashfs::{
    DirLocation, GenericSquashfs, InodeRef, ListingEntry, RepeatedDir, SquashfsVersion, Tables,
};
use crate::traits::types;
use crate::v3::dir::Dir;
use crate::v3::filesystem::node::{Node, NodeHeader, Nodes, SquashfsFileReader};
use crate::v3::filesystem::reader::{FilesystemReader, V3Blocks};
use crate::v3::id::Id;
use crate::v3::inode::{Inode, InodeInner};
use crate::v3::metadata;
use crate::v3::reader::SquashFsReader;
use crate::v4::reader::BufReadSeek;

/// 128KiB
pub const DEFAULT_BLOCK_SIZE: u32 = 0x20000;

/// 4KiB
pub const DEFAULT_PAD_LEN: u32 = 0x1000;

/// 1MiB
pub const MAX_BLOCK_SIZE: u32 = 0x10_0000;

/// 4KiB
pub const MIN_BLOCK_SIZE: u32 = 0x1000;

#[derive(Debug, Copy, Clone, DekuRead, DekuSize, PartialEq, Eq)]
#[deku(
    endian = "ctx_type_endian",
    ctx = "ctx_magic: [u8; 4], ctx_version_major: u16, ctx_version_minor: u16, ctx_type_endian: deku::ctx::Endian"
)]
pub struct SuperBlock {
    #[deku(assert_eq = "ctx_magic")]
    pub magic: [u8; 4],
    pub inode_count: u32,
    pub bytes_used_2: u32,
    pub uid_start_2: u32,
    pub guid_start_2: u32,
    pub inode_table_start_2: u32,
    pub directory_table_start_2: u32,
    pub version_major: u16,
    pub version_minor: u16,
    pub block_size_1: u16,
    pub block_log: u16,
    pub flags: u8,
    pub no_uids: u8,
    pub no_guids: u8,
    pub mkfs_time: u32,
    pub root_inode: u64,
    pub block_size: u32,
    pub fragments: u32,
    pub fragment_table_start_2: u32,
    pub bytes_used: u64,
    pub uid_start: u64,
    pub guid_start: u64,
    pub inode_table_start: u64,
    pub directory_table_start: u64,
    pub fragment_table_start: u64,
    pub unused: u64,
}

pub const NOT_SET: u64 = 0xffff_ffff_ffff_ffff;

impl SuperBlock {
    pub const SIZE: usize = Self::SIZE_BYTES.unwrap();

    pub fn new(kind: Kind) -> Self {
        Self {
            magic: kind.inner.magic,
            inode_count: 0,
            bytes_used_2: 0,
            uid_start_2: 0,
            guid_start_2: 0,
            inode_table_start_2: 0,
            directory_table_start_2: 0,
            version_major: kind.inner.version_major,
            version_minor: kind.inner.version_minor,
            block_size_1: 0,
            block_log: 0,
            flags: 0,
            no_uids: 0,
            no_guids: 0,
            mkfs_time: 0,
            root_inode: 0,
            block_size: 0,
            fragments: 0,
            fragment_table_start_2: 0,
            bytes_used: 0,
            uid_start: 0,
            guid_start: 0,
            inode_table_start: 0,
            directory_table_start: 0,
            fragment_table_start: 0,
            unused: 0,
        }
    }

    /// flag value
    pub fn inodes_uncompressed(&self) -> bool {
        u16::from(self.flags) & Flags::InodesStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn data_block_stored_uncompressed(&self) -> bool {
        u16::from(self.flags) & Flags::DataBlockStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn fragments_stored_uncompressed(&self) -> bool {
        u16::from(self.flags) & Flags::FragmentsStoredUncompressed as u16 != 0
    }

    /// flag value
    pub fn fragments_are_not_used(&self) -> bool {
        u16::from(self.flags) & Flags::FragmentsAreNotUsed as u16 != 0
    }

    /// flag value
    pub fn fragments_are_always_generated(&self) -> bool {
        u16::from(self.flags) & Flags::FragmentsAreAlwaysGenerated as u16 != 0
    }

    /// flag value
    pub fn duplicate_data_removed(&self) -> bool {
        u16::from(self.flags) & Flags::DataHasBeenDeduplicated as u16 != 0
    }

    /// flag value
    pub fn nfs_export_table_exists(&self) -> bool {
        u16::from(self.flags) & Flags::NFSExportTableExists as u16 != 0
    }

    /// If set to true, metadata blocks have a leading check byte
    pub fn check_data(&self) -> bool {
        u16::from(self.flags) & Flags::Unused as u16 != 0
    }
}

/// SquashFS v3 image. See [`GenericSquashfs`].
pub type Squashfs<'b> = GenericSquashfs<'b, V3>;

/// Decodes the SquashFS v3 format for [`GenericSquashfs`]
pub struct V3;

impl<'b> SquashfsVersion<'b> for V3 {
    type SuperBlock = SuperBlock;
    // v3 does not have compression options
    type CompressionOptions = ();
    type Inode = Inode;
    type Dir = Dir;
    type Node = Node<SquashfsFileReader>;
    type Blocks = V3Blocks;
    type FilesystemReader = FilesystemReader<'b>;

    const DEFAULT_KIND: InnerKind = LE_V3_0;
    const REPEATED_DIR: RepeatedDir = RepeatedDir::Skip;

    fn superblock_and_compression_options<R>(
        reader: &mut R,
        kind: &Kind,
    ) -> Result<(SuperBlock, Option<()>), BackhandError>
    where
        R: BufReadSeek,
    {
        // Parse SuperBlock
        let mut container = Reader::new(reader);
        let superblock = SuperBlock::from_reader_with_ctx(
            &mut container,
            (
                kind.inner.magic,
                kind.inner.version_major,
                kind.inner.version_minor,
                kind.inner.type_endian,
            ),
        )?;
        trace!("{:02x?}", superblock);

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

        // v3 doesn't have compression options - always uses gzip
        Ok((superblock, None))
    }

    fn check_positions(superblock: &SuperBlock, total_length: u64) -> Result<(), BackhandError> {
        if superblock.bytes_used > total_length {
            error!("corrupted or invalid bytes_used");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        // check required fields
        if superblock.uid_start > total_length {
            error!("corrupted or invalid xattr_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if superblock.inode_table_start > total_length {
            error!("corrupted or invalid inode_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        if superblock.directory_table_start > total_length {
            error!("corrupted or invalid dir_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }

        if superblock.fragment_table_start != NOT_SET
            && superblock.fragment_table_start > total_length
        {
            error!("corrupted or invalid frag_table");
            return Err(BackhandError::CorruptedOrInvalidSquashfs);
        }
        Ok(())
    }

    fn tables(superblock: &SuperBlock) -> Tables {
        Tables {
            inode_count: superblock.inode_count,
            root_inode: InodeRef::from_raw(superblock.root_inode),
            inode_table: superblock.inode_table_start,
            dir_table: superblock.directory_table_start,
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
                kind.inner.bit_order.unwrap(),
            ),
        )
    }

    fn inode_number(inode: &Inode) -> u32 {
        inode.header.inode_number
    }

    fn dir_location(inode: &Inode) -> Option<DirLocation> {
        match &inode.inner {
            InodeInner::BasicDirectory(dir) => {
                Some(DirLocation::new(dir.start_block, dir.offset, dir.file_size))
            }
            InodeInner::ExtendedDirectory(dir) => {
                Some(DirLocation::new(dir.start_block, dir.block_offset as u16, dir.file_size))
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
        Dir::read_listing(bytes, kind.inner.type_endian, kind.inner.bit_order.unwrap())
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
        _compression_options: Option<()>,
    ) -> Result<FilesystemReader<'b>, BackhandError> {
        let fragments = Some(reader.fragments(superblock, &kind)?);
        let uids = reader.uid(superblock, &kind)?;
        let id_table = uids.into_iter().map(|uid| Id::new(uid.into())).collect();
        Ok(FilesystemReader {
            kind,
            block_size: superblock.block_size,
            block_log: superblock.block_log,
            compressor: None,
            mod_time: superblock.mkfs_time,
            id_table,
            fragments,
            root: Nodes { nodes: vec![] },
            reader: Mutex::new(reader),
            cache: RwLock::default(),
        })
    }

    fn node(
        filesystem: &FilesystemReader<'b>,
        path: PathBuf,
        inode: Inode,
    ) -> Result<Self::Node, BackhandError> {
        // TODO: look up the ids of all nodes. Only the root has its real uid, the others get 0.
        let is_root = path.parent().is_none();
        let id_table = if is_root { filesystem.id_table.as_slice() } else { &[] };
        let header = NodeHeader::from_inode(inode.header, id_table)?;
        Ok(Node { fullpath: path, header, inner: inode.inner.into() })
    }

    fn set_nodes(filesystem: &mut FilesystemReader<'b>, nodes: Vec<Self::Node>) {
        filesystem.root = Nodes { nodes };
    }

    fn get_compressor(_superblock: &SuperBlock) -> types::Compressor {
        // v3 only supports gzip compression
        types::Compressor::Gzip
    }

    fn get_block_size(superblock: &SuperBlock) -> u32 {
        superblock.block_size
    }
}
