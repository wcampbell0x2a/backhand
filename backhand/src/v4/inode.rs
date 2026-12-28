//! Index Node for file or directory

use core::fmt;
use no_std_io2::io::Write;
use std::io::Cursor;

use deku::prelude::*;

use crate::kinds::Kind;
use crate::v4::data::DataSize;
use crate::v4::dir::DirectoryIndex;
use crate::v4::entry::Entry;
use crate::v4::metadata::MetadataWriter;
use crate::v4::squashfs::SuperBlock;

/// Maximum length of a symlink target in bytes, the same as in squashfs-tools
pub(crate) const SYMLINK_TARGET_SIZE_MAX: u32 = 65_535;

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(ctx = "bytes_used: u64, block_size: u32, block_log: u16, type_endian: deku::ctx::Endian")]
#[deku(endian = "type_endian")]
pub struct Inode {
    pub id: InodeId,
    pub header: InodeHeader,
    #[deku(ctx = "*id, bytes_used, block_size, block_log")]
    pub inner: InodeInner,
}

impl Inode {
    pub fn new(id: InodeId, header: InodeHeader, inner: InodeInner) -> Self {
        Inode { id, header, inner }
    }

    /// Write to `m_writer`, creating Entry
    pub(crate) fn to_bytes<'a>(
        &self,
        name: &'a [u8],
        m_writer: &mut MetadataWriter,
        superblock: &SuperBlock,
        kind: &Kind,
    ) -> Entry<'a> {
        let mut inode_bytes = Cursor::new(vec![]);
        let mut writer = Writer::new(&mut inode_bytes);
        self.to_writer(
            &mut writer,
            (
                0xffff_ffff_ffff_ffff, // bytes_used is unused for ctx. set to max
                superblock.block_size,
                superblock.block_log,
                kind.inner.type_endian,
            ),
        )
        .unwrap();
        let start = m_writer.metadata_start;
        let offset = m_writer.uncompressed_bytes.len() as u16;
        m_writer.write_all(inode_bytes.get_ref()).unwrap();

        Entry {
            start,
            offset,
            inode: self.header.inode_number,
            t: self.id,
            name_size: name.len() as u16 - 1,
            name,
        }
    }
}

#[derive(Debug, DekuRead, DekuWrite, DekuSize, Clone, Copy, PartialEq, Eq)]
#[deku(id_type = "u16")]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
#[repr(u16)]
#[rustfmt::skip]
pub enum InodeId {
    BasicDirectory           = 1,
    BasicFile                = 2,
    BasicSymlink             = 3,
    BasicBlockDevice         = 4,
    BasicCharacterDevice     = 5,
    BasicNamedPipe           = 6, // aka FIFO
    BasicSocket              = 7,
    ExtendedDirectory        = 8,
    ExtendedFile             = 9,
    ExtendedSymlink          = 10,
    ExtendedBlockDevice      = 11,
    ExtendedCharacterDevice  = 12,
    ExtendedNamedPipe        = 13,
    ExtendedSocket           = 14,
}

impl InodeId {
    pub(crate) fn into_base_type(self) -> Self {
        match self {
            Self::ExtendedDirectory => InodeId::BasicDirectory,
            Self::ExtendedFile => InodeId::BasicFile,
            Self::ExtendedSymlink => InodeId::BasicSymlink,
            Self::ExtendedBlockDevice => InodeId::BasicBlockDevice,
            Self::ExtendedCharacterDevice => InodeId::BasicCharacterDevice,
            Self::ExtendedNamedPipe => InodeId::BasicNamedPipe,
            Self::ExtendedSocket => InodeId::BasicSocket,
            _ => self,
        }
    }
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(
    ctx = "endian: deku::ctx::Endian, id: InodeId, bytes_used: u64, block_size: u32, block_log: u16"
)]
#[deku(endian = "endian")]
#[deku(id = "id")]
pub enum InodeInner {
    #[deku(id = "InodeId::BasicDirectory")]
    BasicDirectory(BasicDirectory),

    #[deku(id = "InodeId::BasicFile")]
    BasicFile(#[deku(ctx = "block_size, block_log")] BasicFile),

    #[deku(id = "InodeId::BasicSymlink")]
    BasicSymlink(BasicSymlink),

    #[deku(id = "InodeId::BasicBlockDevice")]
    BasicBlockDevice(BasicDeviceSpecialFile),

    #[deku(id = "InodeId::BasicCharacterDevice")]
    BasicCharacterDevice(BasicDeviceSpecialFile),

    #[deku(id = "InodeId::BasicNamedPipe")]
    BasicNamedPipe(IPCNode),

    #[deku(id = "InodeId::BasicSocket")]
    BasicSocket(IPCNode),

    #[deku(id = "InodeId::ExtendedDirectory")]
    ExtendedDirectory(ExtendedDirectory),

    #[deku(id = "InodeId::ExtendedFile")]
    ExtendedFile(#[deku(ctx = "bytes_used, block_size, block_log")] ExtendedFile),

    #[deku(id = "InodeId::ExtendedSymlink")]
    ExtendedSymlink(ExtendedSymlink),

    #[deku(id = "InodeId::ExtendedBlockDevice")]
    ExtendedBlockDevice(ExtendedDeviceSpecialFile),

    #[deku(id = "InodeId::ExtendedCharacterDevice")]
    ExtendedCharacterDevice(ExtendedDeviceSpecialFile),

    #[deku(id = "InodeId::ExtendedNamedPipe")]
    ExtendedNamedPipe(ExtendedIPCNode),

    #[deku(id = "InodeId::ExtendedSocket")]
    ExtendedSocket(ExtendedIPCNode),
}

#[derive(Debug, DekuRead, DekuWrite, DekuSize, Clone, Copy, PartialEq, Eq, Default)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct InodeHeader {
    pub permissions: u16,
    /// index into id table
    pub uid: u16,
    /// index into id table
    pub gid: u16,
    pub mtime: u32,
    pub inode_number: u32,
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct BasicDirectory {
    pub block_index: u32,
    pub link_count: u32,
    pub file_size: u16,
    pub block_offset: u16,
    pub parent_inode: u32,
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct ExtendedDirectory {
    pub link_count: u32,
    pub file_size: u32,
    pub block_index: u32,
    pub parent_inode: u32,
    pub index_count: u16,
    pub block_offset: u16,
    pub xattr_index: u32,
    #[deku(count = "*index_count")]
    pub dir_index: Vec<DirectoryIndex>,
}

#[allow(non_upper_case_globals)]
const TiB2: u128 = 0x200_0000_0000;

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian, block_size: u32, block_log: u16")]
pub struct BasicFile {
    pub blocks_start: u32,
    pub frag_index: u32,
    pub block_offset: u32,
    #[deku(assert = "((*file_size as u128) < TiB2)")]
    pub file_size: u32,
    #[deku(count = "block_count(block_size, block_log, *frag_index, *file_size as u64)")]
    pub block_sizes: Vec<DataSize>,
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(
    endian = "endian",
    ctx = "endian: deku::ctx::Endian, bytes_used: u64, block_size: u32, block_log: u16"
)]
pub struct ExtendedFile {
    pub blocks_start: u64,
    #[deku(assert = "((*file_size as u128) < TiB2)")]
    pub file_size: u64,
    pub sparse: u64,
    pub link_count: u32,
    pub frag_index: u32,
    pub block_offset: u32,
    pub xattr_index: u32,
    #[deku(count = "block_count(block_size, block_log, *frag_index, *file_size)")]
    pub block_sizes: Vec<DataSize>,
}

fn block_count(block_size: u32, block_log: u16, fragment: u32, file_size: u64) -> u64 {
    const NO_FRAGMENT: u32 = 0xffffffff;

    if fragment == NO_FRAGMENT {
        (file_size + u64::from(block_size) - 1) >> block_log
    } else {
        file_size >> block_log
    }
}

#[derive(DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct BasicSymlink {
    pub link_count: u32,
    #[deku(assert = "*target_size <= SYMLINK_TARGET_SIZE_MAX")]
    pub target_size: u32,
    #[deku(count = "target_size")]
    pub target_path: Vec<u8>,
}

impl fmt::Debug for BasicSymlink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BasicSymlink")
            .field("link_count", &self.link_count)
            .field("target_size", &self.target_size)
            .field("target_path", &self.target_ref())
            .finish()
    }
}
impl BasicSymlink {
    fn target_ref(&self) -> &str {
        core::str::from_utf8(&self.target_path).unwrap()
    }

    pub fn target(&self) -> String {
        self.target_ref().to_owned()
    }
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct BasicDeviceSpecialFile {
    pub link_count: u32,
    pub device_number: u32,
}

#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct IPCNode {
    pub link_count: u32,
}

/// `SQUASHFS_LSYMLINK_TYPE` (10).
///
/// Same layout as [`BasicSymlink`], with a trailing xattr index.
#[derive(DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct ExtendedSymlink {
    pub link_count: u32,
    #[deku(assert = "*target_size <= SYMLINK_TARGET_SIZE_MAX")]
    pub target_size: u32,
    #[deku(count = "target_size")]
    pub target_path: Vec<u8>,
    pub xattr_index: u32,
}

impl fmt::Debug for ExtendedSymlink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtendedSymlink")
            .field("link_count", &self.link_count)
            .field("target_size", &self.target_size)
            .field("target_path", &self.target_ref())
            .field("xattr_index", &self.xattr_index)
            .finish()
    }
}
impl ExtendedSymlink {
    fn target_ref(&self) -> &str {
        core::str::from_utf8(&self.target_path).unwrap()
    }

    pub fn target(&self) -> String {
        self.target_ref().to_owned()
    }
}

/// `SQUASHFS_LBLKDEV_TYPE` (11) / `SQUASHFS_LCHRDEV_TYPE` (12).
///
/// Same layout as [`BasicDeviceSpecialFile`], with a trailing xattr index.
#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct ExtendedDeviceSpecialFile {
    pub link_count: u32,
    pub device_number: u32,
    pub xattr_index: u32,
}

/// `SQUASHFS_LFIFO_TYPE` (13) / `SQUASHFS_LSOCKET_TYPE` (14).
///
/// Same layout as [`IPCNode`], with a trailing xattr index.
#[derive(Debug, DekuRead, DekuWrite, Clone, PartialEq, Eq)]
#[deku(endian = "endian", ctx = "endian: deku::ctx::Endian")]
pub struct ExtendedIPCNode {
    pub link_count: u32,
    pub xattr_index: u32,
}

#[cfg(test)]
mod tests {
    use deku::ctx::Endian;

    use super::*;

    /// Bytes of a basic symlink inode with a target of `target_size` bytes
    fn symlink_bytes(target_size: u32) -> Vec<u8> {
        let link_count = 1_u32.to_le_bytes();
        let target = vec![b'a'; target_size as usize];
        [&link_count[..], &target_size.to_le_bytes(), &target].concat()
    }

    #[test]
    fn symlink_target_size_limit() {
        for target_size in [0, 255, 256, 4095, SYMLINK_TARGET_SIZE_MAX] {
            let basic_bytes = symlink_bytes(target_size);
            let mut cursor = Cursor::new(&basic_bytes);
            let basic =
                BasicSymlink::from_reader_with_ctx(&mut Reader::new(&mut cursor), Endian::Little)
                    .unwrap();
            assert_eq!(basic.target_path, vec![b'a'; target_size as usize]);

            let extended_bytes = [&basic_bytes[..], &7_u32.to_le_bytes()].concat();
            let mut cursor = Cursor::new(&extended_bytes);
            let extended = ExtendedSymlink::from_reader_with_ctx(
                &mut Reader::new(&mut cursor),
                Endian::Little,
            )
            .unwrap();
            assert_eq!(extended.target_path, basic.target_path);
            assert_eq!(extended.xattr_index, 7);
        }
    }

    #[test]
    fn symlink_target_over_limit_is_an_error() {
        let bytes = [symlink_bytes(SYMLINK_TARGET_SIZE_MAX + 1), vec![0; 4]].concat();
        let mut cursor = Cursor::new(&bytes);
        let basic =
            BasicSymlink::from_reader_with_ctx(&mut Reader::new(&mut cursor), Endian::Little);
        assert!(matches!(basic, Err(DekuError::Assertion(_))));

        let mut cursor = Cursor::new(&bytes);
        let extended =
            ExtendedSymlink::from_reader_with_ctx(&mut Reader::new(&mut cursor), Endian::Little);
        assert!(matches!(extended, Err(DekuError::Assertion(_))));
    }
}
