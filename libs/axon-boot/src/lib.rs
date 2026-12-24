#![no_std]
#![forbid(unsafe_code)]
//! Canonical AXBOOTFS v1: LE header (24 bytes), sorted 56-byte records,
//! contiguous UTF-8 names, then page-aligned file extents. No allocation.
pub mod drivers;
pub mod elf;
use sha2::{Digest, Sha256};
pub const MAGIC: &[u8; 8] = b"AXBOOTFS";
pub const VERSION: u32 = 1;
pub const HEADER: usize = 24;
pub const RECORD: usize = 56;
pub const PAGE: usize = 4096;
pub const MAX_FILES: usize = 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Format,
    Bounds,
    Name,
    Digest,
    Elf,
}
fn word<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N], Error> {
    b.get(at..at.checked_add(N).ok_or(Error::Bounds)?)
        .ok_or(Error::Bounds)?
        .try_into()
        .map_err(|_| Error::Bounds)
}
fn u32_at(b: &[u8], at: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(word(b, at)?))
}
fn u64_at(b: &[u8], at: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(word(b, at)?))
}
fn size(v: u64) -> Result<usize, Error> {
    v.try_into().map_err(|_| Error::Bounds)
}
fn aligned(v: usize) -> Result<usize, Error> {
    v.checked_add(PAGE - 1)
        .map(|v| v & !(PAGE - 1))
        .ok_or(Error::Bounds)
}
#[derive(Clone)]
pub struct BootFs<'a> {
    bytes: &'a [u8],
    count: usize,
}
impl<'a> BootFs<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.get(..8) != Some(MAGIC)
            || u32_at(bytes, 8)? != VERSION
            || u64_at(bytes, 16)? != HEADER as u64
        {
            return Err(Error::Format);
        }
        let count = u32_at(bytes, 12)? as usize;
        if count > MAX_FILES {
            return Err(Error::Bounds);
        }
        let fs = Self { bytes, count };
        let mut names = HEADER + RECORD * count;
        let mut prev = "";
        for i in 0..count {
            let r = fs.record(i)?;
            let (name, _) = fs.entry(i)?;
            if name <= prev
                || name.contains(['/', '\\', '\0'])
                || matches!(name, "." | "..")
                || u32_at(r, 0)? as usize != names
            {
                return Err(Error::Name);
            }
            names = names.checked_add(name.len()).ok_or(Error::Bounds)?;
            prev = name;
        }
        let mut offset = aligned(names)?;
        for i in 0..count {
            let r = fs.record(i)?;
            let (_, data) = fs.entry(i)?;
            if size(u64_at(r, 8)?)? != offset {
                return Err(Error::Bounds);
            }
            offset = aligned(offset.checked_add(data.len()).ok_or(Error::Bounds)?)?;
            if Sha256::digest(data)[..] != r[24..56] {
                return Err(Error::Digest);
            }
        }
        if offset != bytes.len() {
            return Err(Error::Bounds);
        }
        Ok(fs)
    }
    fn record(&self, i: usize) -> Result<&'a [u8], Error> {
        let start = HEADER + i * RECORD;
        self.bytes.get(start..start + RECORD).ok_or(Error::Bounds)
    }
    fn entry(&self, i: usize) -> Result<(&'a str, &'a [u8]), Error> {
        let r = self.record(i)?;
        let range = |start: usize, len: usize| {
            self.bytes
                .get(start..start.checked_add(len).ok_or(Error::Bounds)?)
                .ok_or(Error::Bounds)
        };
        let name = core::str::from_utf8(range(u32_at(r, 0)? as usize, u32_at(r, 4)? as usize)?)
            .map_err(|_| Error::Name)?;
        Ok((name, range(size(u64_at(r, 8)?)?, size(u64_at(r, 16)?)?)?))
    }
    pub fn get(&self, name: &str) -> Option<&'a [u8]> {
        (0..self.count).find_map(|i| {
            let (key, data) = self.entry(i).ok()?;
            (key == name).then_some(data)
        })
    }
}
