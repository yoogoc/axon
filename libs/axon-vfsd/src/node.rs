use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind { File, Directory }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { NotFound, AlreadyExists, NotDirectory, InvalidName }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node { pub id: u64, pub parent: Option<u64>, pub kind: NodeKind, pub name: &'static str }
pub struct Tree { nodes: Vec<Node>, next: u64 }
impl Tree {
    pub const fn new() -> Self { Self { nodes: Vec::new(), next: 1 } }
    pub fn root(&mut self) -> Node { if let Some(node) = self.nodes.first().copied() { return node; } let node = Node { id: 0, parent: None, kind: NodeKind::Directory, name: "/" }; self.nodes.push(node); node }
    pub fn create(&mut self, parent: u64, name: &'static str, kind: NodeKind) -> Result<Node, Error> { if name.is_empty() || name.contains('/') { return Err(Error::InvalidName); } let p = self.nodes.iter().find(|n| n.id == parent).ok_or(Error::NotFound)?; if p.kind != NodeKind::Directory { return Err(Error::NotDirectory); } if self.nodes.iter().any(|n| n.parent == Some(parent) && n.name == name) { return Err(Error::AlreadyExists); } let node = Node { id: self.next, parent: Some(parent), kind, name }; self.next += 1; self.nodes.push(node); Ok(node) }
    pub fn lookup(&self, parent: u64, name: &str) -> Result<Node, Error> { self.nodes.iter().copied().find(|n| n.parent == Some(parent) && n.name == name).ok_or(Error::NotFound) }
    pub fn children(&self, parent: u64, output: &mut Vec<Node>) -> Result<(), Error> { if self.nodes.iter().find(|n| n.id == parent).map(|n| n.kind) != Some(NodeKind::Directory) { return Err(Error::NotDirectory); } output.extend(self.nodes.iter().copied().filter(|n| n.parent == Some(parent))); Ok(()) }
}
#[cfg(test)]
mod tests { use super::*; #[test] fn creates_and_looks_up_nodes() { let mut tree = Tree::new(); let root = tree.root(); let file = tree.create(root.id, "hello", NodeKind::File).unwrap(); assert_eq!(tree.lookup(root.id, "hello").unwrap(), file); assert_eq!(tree.create(root.id, "hello", NodeKind::File), Err(Error::AlreadyExists)); } #[test] fn lists_children() { let mut tree = Tree::new(); let root = tree.root(); tree.create(root.id, "a", NodeKind::File).unwrap(); tree.create(root.id, "b", NodeKind::Directory).unwrap(); let mut output = Vec::new(); tree.children(root.id, &mut output).unwrap(); assert_eq!(output.len(), 2); } }
