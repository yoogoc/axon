use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Directory,
    Symlink,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotFound,
    AlreadyExists,
    NotDirectory,
    InvalidName,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
    pub id: u64,
    pub parent: Option<u64>,
    pub kind: NodeKind,
    pub name: &'static str,
}
pub struct Tree {
    nodes: Vec<Node>,
    data: Vec<(u64, &'static [u8])>,
    next: u64,
}
impl Tree {
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            data: Vec::new(),
            next: 1,
        }
    }
    pub fn root(&mut self) -> Node {
        if let Some(n) = self.nodes.first().copied() {
            return n;
        }
        let n = Node {
            id: 0,
            parent: None,
            kind: NodeKind::Directory,
            name: "/",
        };
        self.nodes.push(n);
        n
    }
    pub fn create(
        &mut self,
        parent: u64,
        name: &'static str,
        kind: NodeKind,
    ) -> Result<Node, Error> {
        if name.is_empty() || name.contains('/') {
            return Err(Error::InvalidName);
        }
        let p = self
            .nodes
            .iter()
            .find(|n| n.id == parent)
            .ok_or(Error::NotFound)?;
        if p.kind != NodeKind::Directory {
            return Err(Error::NotDirectory);
        }
        if self
            .nodes
            .iter()
            .any(|n| n.parent == Some(parent) && n.name == name)
        {
            return Err(Error::AlreadyExists);
        }
        let n = Node {
            id: self.next,
            parent: Some(parent),
            kind,
            name,
        };
        self.next += 1;
        self.nodes.push(n);
        Ok(n)
    }
    pub fn lookup(&self, parent: u64, name: &str) -> Result<Node, Error> {
        self.nodes
            .iter()
            .copied()
            .find(|n| n.parent == Some(parent) && n.name == name)
            .ok_or(Error::NotFound)
    }
    pub fn children(&self, parent: u64, out: &mut Vec<Node>) -> Result<(), Error> {
        if self.nodes.iter().find(|n| n.id == parent).map(|n| n.kind) != Some(NodeKind::Directory) {
            return Err(Error::NotDirectory);
        }
        out.extend(
            self.nodes
                .iter()
                .copied()
                .filter(|n| n.parent == Some(parent)),
        );
        Ok(())
    }
    pub fn write(&mut self, id: u64, bytes: &'static [u8]) -> Result<(), Error> {
        if self.nodes.iter().find(|n| n.id == id).map(|n| n.kind) != Some(NodeKind::File) {
            return Err(Error::NotFound);
        }
        if let Some(d) = self.data.iter_mut().find(|d| d.0 == id) {
            d.1 = bytes
        } else {
            self.data.push((id, bytes))
        }
        Ok(())
    }
    pub fn read(&self, id: u64) -> Result<&'static [u8], Error> {
        self.data
            .iter()
            .find(|d| d.0 == id)
            .map(|d| d.1)
            .ok_or(Error::NotFound)
    }
    pub fn symlink(
        &mut self,
        parent: u64,
        name: &'static str,
        target: &'static str,
    ) -> Result<Node, Error> {
        let n = self.create(parent, name, NodeKind::Symlink)?;
        self.data.push((n.id, target.as_bytes()));
        Ok(n)
    }
    pub fn resolve_path(&self, root: u64, path: &str) -> Result<Node, Error> {
        if !path.starts_with('/') {
            return Err(Error::InvalidName);
        }
        let mut c = self
            .nodes
            .iter()
            .find(|n| n.id == root)
            .copied()
            .ok_or(Error::NotFound)?;
        for p in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            c = if p == ".." {
                self.nodes
                    .iter()
                    .find(|n| n.id == c.parent.unwrap_or(c.id))
                    .copied()
                    .ok_or(Error::NotFound)?
            } else {
                self.lookup(c.id, p)?
            }
        }
        Ok(c)
    }
}
impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symlink_stores_target() {
        let mut t = Tree::new();
        let r = t.root();
        let l = t.symlink(r.id, "link", "/target").unwrap();
        assert_eq!(t.read(l.id).unwrap(), b"/target");
    }
}
