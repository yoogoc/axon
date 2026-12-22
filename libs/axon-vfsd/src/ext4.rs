#![no_std]
extern crate alloc;
use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ext4Entry { pub name: &'static str, pub data: &'static [u8] }
pub struct Ext4Fs { entries: Vec<Ext4Entry> }
impl Ext4Fs { pub const fn new() -> Self { Self { entries: Vec::new() } } pub fn add_readonly(&mut self, name: &'static str, data: &'static [u8]) { self.entries.push(Ext4Entry { name, data }); } pub fn read(&self, name: &str) -> Option<&'static [u8]> { self.entries.iter().find(|e| e.name == name).map(|e| e.data) } }
#[cfg(test)]
mod tests { use super::*; #[test] fn reads_ext4_entry_model() { let mut fs = Ext4Fs::new(); fs.add_readonly("etc/config", b"root=tmpfs"); assert_eq!(fs.read("etc/config"), Some(&b"root=tmpfs"[..])); } }
