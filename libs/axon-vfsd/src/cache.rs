use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheError {
    Full,
    NotFound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Page {
    pub file: u64,
    pub index: u64,
    pub data: &'static [u8],
    pub dirty: bool,
}

pub struct PageCache {
    capacity: usize,
    pages: Vec<Page>,
}
impl PageCache {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            pages: Vec::new(),
        }
    }
    pub fn insert(&mut self, page: Page) -> Result<(), CacheError> {
        if let Some(existing) = self
            .pages
            .iter_mut()
            .find(|p| p.file == page.file && p.index == page.index)
        {
            *existing = page;
            return Ok(());
        }
        if self.pages.len() >= self.capacity {
            return Err(CacheError::Full);
        }
        self.pages.push(page);
        Ok(())
    }
    pub fn get(&self, file: u64, index: u64) -> Result<Page, CacheError> {
        self.pages
            .iter()
            .copied()
            .find(|p| p.file == file && p.index == index)
            .ok_or(CacheError::NotFound)
    }
    pub fn mark_dirty(&mut self, file: u64, index: u64) -> Result<(), CacheError> {
        let page = self
            .pages
            .iter_mut()
            .find(|p| p.file == file && p.index == index)
            .ok_or(CacheError::NotFound)?;
        page.dirty = true;
        Ok(())
    }
    pub fn len(&self) -> usize {
        self.pages.len()
    }
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caches_and_marks_pages_dirty() {
        let mut cache = PageCache::new(1);
        cache
            .insert(Page {
                file: 1,
                index: 0,
                data: b"page",
                dirty: false,
            })
            .unwrap();
        cache.mark_dirty(1, 0).unwrap();
        assert!(cache.get(1, 0).unwrap().dirty);
        assert_eq!(
            cache.insert(Page {
                file: 2,
                index: 0,
                data: b"x",
                dirty: false
            }),
            Err(CacheError::Full)
        );
    }
}
