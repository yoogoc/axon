use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind { File, Directory }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { NotFound, AlreadyExists, NotDirectory, InvalidName }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node { pub id: u64, pub parent: Option<u64>, pub kind: NodeKind, pub name: &'static str }
pub struct Tree { nodes: Vec<Node>, data: Vec<(u64, &'static [u8])>, next: u64 }
impl Tree {
    pub const fn new() -> Self { Self { nodes: Vec::new(), data: Vec::new(), next: 1 } }
    pub fn root(&mut self) -> Node { if let Some(node) = self.nodes.first().copied() { return node; } let node = Node { id: 0, parent: None, kind: NodeKind::Directory, name: "/" }; self.nodes.push(node); node }
    pub fn create(&mut self, parent: u64, name: &'static str, kind: NodeKind) -> Result<Node, Error> { if name.is_empty() || name.contains('/') { return Err(Error::InvalidName); } let p = self.nodes.iter().find(|n| n.id == parent).ok_or(Error::NotFound)?; if p.kind != NodeKind::Directory { return Err(Error::NotDirectory); } if self.nodes.iter().any(|n| n.parent == Some(parent) && n.name == name) { return Err(Error::AlreadyExists); } let node = Node { id: self.next, parent: Some(parent), kind, name }; self.next += 1; self.nodes.push(node); Ok(node) }
    pub fn lookup(&self, parent: u64, name: &str) -> Result<Node, Error> { self.nodes.iter().copied().find(|n| n.parent == Some(parent) && n.name == name).ok_or(Error::NotFound) }
    pub fn children(&self, parent: u64, output: &mut Vec<Node>) -> Result<(), Error> { if self.nodes.iter().find(|n| n.id == parent).map(|n| n.kind) != Some(NodeKind::Directory) { return Err(Error::NotDirectory); } output.extend(self.nodes.iter().copied().filter(|n| n.parent == Some(parent))); Ok(()) }
    pub fn write(&mut self, id: u64, bytes: &'static [u8]) -> Result<(), Error> { if self.nodes.iter().find(|n| n.id == id).map(|n| n.kind) != Some(NodeKind::File) { return Err(Error::NotFound); } if let Some(data) = self.data.iter_mut().find(|d| d.0 == id) { data.1 = bytes; } else { self.data.push((id, bytes)); } Ok(()) }
    pub fn read(&self, id: u64) -> Result<&'static [u8], Error> { self.data.iter().find(|d| d.0 == id).map(|d| d.1).ok_or(Error::NotFound) }
    pub fn resolve_path(&self, root: u64, path: &str) -> Result<Node, Error> { if !path.starts_with('/') { return Err(Error::InvalidName); } let mut current = self.nodes.iter().find(|n| n.id == root).copied().ok_or(Error::NotFound)?; for component in path.split('/').filter(|part| !part.is_empty() && *part != ".") { current = if component == ".." { self.nodes.iter().find(|n| n.id == current.parent.unwrap_or(current.id)).copied().ok_or(Error::NotFound)? } else { self.lookup(current.id, component)? }; } Ok(current) }
}
#[cfg(test)]
mod tests { use super::*; #[test] fn creates_reads_and_resolves() { let mut tree = Tree::new(); let root = tree.root(); let dir = tree.create(root.id, "dir", NodeKind::Directory).unwrap(); let file = tree.create(dir.id, "hello", NodeKind::File).unwrap(); tree.write(file.id, b"data").unwrap(); assert_eq!(tree.read(file.id).unwrap(), b"data"); assert_eq!(tree.resolve_path(root.id, "/dir/hello").unwrap(), file); assert_eq!(tree.resolve_path(dir.id, "/../dir").unwrap(), dir); } }
