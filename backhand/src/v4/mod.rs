//! SquashFS v4 implementation

pub mod compressor;
pub mod data;
pub mod dir;
pub mod entry;
pub mod filesystem;
pub mod fragment;
pub mod id;
pub mod inode;
pub mod metadata;
pub mod reader;
pub mod squashfs;
pub mod unix_string;

pub use squashfs::V4;
