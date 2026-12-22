extern crate alloc;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
    NotFound,
    AlreadyExists,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub name: &'static str,
    pub data: &'static [u8],
}
pub struct Tmpfs {
    capacity: usize,
    files: Vec<File>,
}
impl Tmpfs {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            files: Vec::new(),
        }
    }
    pub fn create(&mut self, name: &'static str, data: &'static [u8]) -> Result<(), Error> {
        if self.files.iter().any(|f| f.name == name) {
            return Err(Error::AlreadyExists);
        }
        if self.files.len() >= self.capacity {
            return Err(Error::Full);
        }
        self.files.push(File { name, data });
        Ok(())
    }
    pub fn read(&self, name: &str) -> Result<&'static [u8], Error> {
        self.files
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.data)
            .ok_or(Error::NotFound)
    }
    pub fn len(&self) -> usize {
        self.files.len()
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
    pub fn unlink(&mut self, name: &str) -> Result<(), Error> {
        let index = self
            .files
            .iter()
            .position(|file| file.name == name)
            .ok_or(Error::NotFound)?;
        self.files.remove(index);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn creates_and_reads_tmpfs_files() {
        let mut fs = Tmpfs::new(1);
        fs.create("hello", b"world").unwrap();
        assert_eq!(fs.read("hello").unwrap(), b"world");
        assert_eq!(fs.create("again", b"x"), Err(Error::Full));
    }
}
