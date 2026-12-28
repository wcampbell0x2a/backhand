//! Reader traits

use no_std_io2::io::Seek;
use std::io::{BufRead, Cursor, SeekFrom, Write};

use deku::prelude::*;

use super::fragment::Fragment;
use super::metadata::METADATA_MAXSIZE;
use super::squashfs::SuperBlock;
use super::{fragment, metadata};
use crate::error::BackhandError;
use crate::kinds::Kind;

/// Pseudo-Trait for BufRead + Seek
pub trait BufReadSeek: BufRead + Seek + Send {}
impl<T: BufRead + Seek + Send> BufReadSeek for T {}

/// Pseudo-Trait for Write + Seek
pub trait WriteSeek: Write + Seek {}
impl<T: Write + Seek> WriteSeek for T {}

impl<T: BufReadSeek> SquashFsReader for T {}

/// Squashfs data extraction methods implemented over [`BufReadSeek`]
pub trait SquashFsReader: BufReadSeek {
    /// Parse Fragment Table
    fn fragments(
        &mut self,
        superblock: &SuperBlock,
        kind: &Kind,
    ) -> Result<Vec<Fragment>, BackhandError> {
        self.fragment_lookup_table(
            superblock,
            superblock.fragment_table_start,
            u64::from(superblock.fragments) * fragment::SIZE as u64,
            kind,
        )
    }

    /// Parse UID Table
    fn uid(&mut self, superblock: &SuperBlock, kind: &Kind) -> Result<Vec<u16>, BackhandError> {
        let ptr = superblock.uid_start;
        let count = superblock.no_uids as u64;
        self.seek(SeekFrom::Start(ptr))?;

        // I wish self was Read here, but this works
        let mut buf = vec![0u8; count as usize * core::mem::size_of::<u16>()];
        self.read_exact(&mut buf)?;

        let mut cursor = Cursor::new(buf);
        let mut deku_reader = Reader::new(&mut cursor);
        let mut table = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let v = u16::from_reader_with_ctx(
                &mut deku_reader,
                (kind.inner.type_endian, kind.inner.bit_order.unwrap()),
            )?;
            table.push(v);
        }

        Ok(table)
    }

    /// Parse Fragment Lookup Table (specialized for Fragment context)
    fn fragment_lookup_table(
        &mut self,
        superblock: &SuperBlock,
        seek: u64,
        size: u64,
        kind: &Kind,
    ) -> Result<Vec<Fragment>, BackhandError> {
        trace!(
            "fragment_lookup_table: seek=0x{:x}, size={}, fragments={}",
            seek, size, superblock.fragments
        );

        // V3 fragment table parsing follows the same pattern as v4:
        // 1. Read index table that points to metadata blocks
        // 2. Read metadata blocks to get fragment entries

        // Calculate number of metadata blocks needed
        let fragment_count = superblock.fragments as u64;
        let fragment_bytes = fragment_count * fragment::SIZE as u64;
        let metadata_block_count = fragment_bytes.div_ceil(METADATA_MAXSIZE as u64);

        trace!(
            "fragment_lookup_table: {} fragments need {} metadata blocks",
            fragment_count, metadata_block_count
        );

        // Read the index table (pointers to metadata blocks)
        self.seek(SeekFrom::Start(seek))?;
        let index_size = metadata_block_count * core::mem::size_of::<u64>() as u64;
        let mut index_buf = vec![0u8; index_size as usize];
        self.read_exact(&mut index_buf)?;

        // Parse the index table
        let mut index_ptrs = vec![];
        let mut cursor = Cursor::new(&index_buf);
        let mut reader = Reader::new(&mut cursor);

        for i in 0..metadata_block_count {
            let ptr = u64::from_reader_with_ctx(
                &mut reader,
                (kind.inner.type_endian, kind.inner.bit_order.unwrap()),
            )?;
            trace!("Fragment metadata block {}: pointer 0x{:x}", i, ptr);
            index_ptrs.push(ptr);
        }

        // Read fragments from metadata blocks
        let mut ret_vec = vec![];
        let mut fragments_read = 0;

        for (i, &ptr) in index_ptrs.iter().enumerate() {
            if fragments_read >= fragment_count {
                break;
            }

            let fragments_in_this_block = core::cmp::min(
                fragment_count - fragments_read,
                METADATA_MAXSIZE as u64 / fragment::SIZE as u64,
            );

            trace!(
                "Reading {} fragments from metadata block {} at 0x{:x}",
                fragments_in_this_block, i, ptr
            );

            self.seek(SeekFrom::Start(ptr))?;
            let block_fragments = self.fragment_metadata_with_count(superblock, ptr, 1, kind)?;

            // Only take the fragments we need
            let take_count =
                core::cmp::min(block_fragments.len(), fragments_in_this_block as usize);
            ret_vec.extend_from_slice(&block_fragments[..take_count]);
            fragments_read += take_count as u64;
        }

        trace!("fragment_lookup_table: successfully read {} fragments", ret_vec.len());
        Ok(ret_vec)
    }

    /// Parse count of Fragment `Metadata` blocks
    fn fragment_metadata_with_count(
        &mut self,
        superblock: &SuperBlock,
        seek: u64,
        count: u64,
        kind: &Kind,
    ) -> Result<Vec<Fragment>, BackhandError> {
        trace!("fragment_metadata_with_count: seek=0x{:02x}, count={}", seek, count);
        self.seek(SeekFrom::Start(seek))?;

        let mut all_bytes = vec![];
        for i in 0..count {
            let pos_before = self.stream_position()?;
            let mut bytes = metadata::read_block(self, superblock, kind)?;
            let pos_after = self.stream_position()?;
            trace!(
                "fragment metadata block {}: pos 0x{:x} -> 0x{:x}, read {} decompressed bytes, first 20: {:02x?}",
                i,
                pos_before,
                pos_after,
                bytes.len(),
                &bytes[..core::cmp::min(20, bytes.len())]
            );
            all_bytes.append(&mut bytes);
        }

        trace!(
            "fragment_metadata_with_count: total decompressed bytes: {}, content: {:02x?}",
            all_bytes.len(),
            &all_bytes[..core::cmp::min(50, all_bytes.len())]
        );

        let mut ret_vec = vec![];
        // Read until we fail to turn bytes into Fragment
        let mut cursor = Cursor::new(&all_bytes);
        let mut container = Reader::new(&mut cursor);
        loop {
            match Fragment::from_reader_with_ctx(
                &mut container,
                (kind.inner.type_endian, kind.inner.bit_order.unwrap()),
            ) {
                Ok(t) => {
                    trace!("Parsed fragment: {:?}", t);
                    ret_vec.push(t);
                }
                Err(e) => {
                    trace!("Failed to parse more fragments: {:?}", e);
                    break;
                }
            }
        }

        Ok(ret_vec)
    }
}
