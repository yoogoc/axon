use crate::{
    BlockDevice, BlockDeviceWrite, NodeKind, PathSource, ProviderDirEntry, ProviderStats,
    ReadOnlyFilesystem, ResolveError, SECTOR_SIZE,
};
use alloc::{string::String, vec, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    Invalid,
    NotFound,
    NotFile,
    Io(E),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: NodeKind,
    pub size: u32,
    pub cluster: u16,
}

pub struct OpenFile(Entry);

impl OpenFile {
    pub fn size(&self) -> u64 {
        u64::from(self.0.size)
    }
}

pub struct Fat16<D> {
    device: D,
    sectors_per_cluster: u8,
    fat_start: u64,
    sectors_per_fat: u16,
    fat_count: u8,
    root_start: u64,
    root_entries: u16,
    root_sectors: u64,
    data_start: u64,
    cluster_count: u32,
}

impl<D: BlockDevice> PathSource for Fat16<D> {
    fn root_id(&mut self) -> u64 {
        0
    }

    fn lookup_child(&mut self, parent: u64, name: &[u8]) -> Result<(u64, NodeKind), ResolveError> {
        let name = core::str::from_utf8(name).map_err(|_| ResolveError::NotFound)?;
        let directory = if parent == 0 {
            None
        } else {
            let entry = self.entry_at_slot(parent).map_err(ResolveError::Fat16)?;
            if entry.kind != NodeKind::Directory {
                return Err(ResolveError::NotDirectory);
            }
            Some(entry.cluster)
        };
        let mut result = None;
        self.visit_directory(directory, |slot, entry| {
            if entry.name.eq_ignore_ascii_case(name) {
                result = Some((slot, entry.kind));
                core::ops::ControlFlow::Break(())
            } else {
                core::ops::ControlFlow::Continue(())
            }
        })
        .map_err(ResolveError::Fat16)?;
        result.ok_or(ResolveError::NotFound)
    }

    fn link_target(&mut self, _: u64) -> Result<Vec<u8>, ResolveError> {
        Err(ResolveError::NotFound)
    }
}

impl<D: BlockDevice> Fat16<D> {
    pub fn mount(mut device: D) -> Result<Self, Error<crate::BlockError>> {
        let mut boot = [0; SECTOR_SIZE];
        device.read_sectors(0, &mut boot).map_err(Error::Io)?;
        if boot[510..512] != [0x55, 0xaa] || u16::from_le_bytes([boot[11], boot[12]]) != 512 {
            return Err(Error::Invalid);
        }
        let reserved = u16::from_le_bytes([boot[14], boot[15]]);
        let fats = boot[16];
        let root_entries = u16::from_le_bytes([boot[17], boot[18]]);
        let sectors_per_fat = u16::from_le_bytes([boot[22], boot[23]]);
        let sectors_per_cluster = boot[13];
        let total = {
            let short = u16::from_le_bytes([boot[19], boot[20]]) as u32;
            if short != 0 {
                short as u64
            } else {
                u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]]) as u64
            }
        };
        let root_sectors = (u64::from(root_entries) * 32).div_ceil(512);
        let fat_start = u64::from(reserved);
        let root_start = fat_start
            .checked_add(u64::from(fats) * u64::from(sectors_per_fat))
            .ok_or(Error::Invalid)?;
        let data_start = root_start.checked_add(root_sectors).ok_or(Error::Invalid)?;
        let fat_end = fat_start
            .checked_add(u64::from(fats) * u64::from(sectors_per_fat))
            .ok_or(Error::Invalid)?;
        if sectors_per_cluster == 0
            || !sectors_per_cluster.is_power_of_two()
            || fats == 0
            || reserved == 0
            || sectors_per_fat == 0
            || root_entries == 0
            || data_start >= total
            || fat_end > total
            || total > device.sector_count()
        {
            return Err(Error::Invalid);
        }
        let data_sectors = total - data_start;
        let cluster_count = data_sectors / u64::from(sectors_per_cluster);
        if !(4085..=65524).contains(&cluster_count) {
            return Err(Error::Invalid);
        }
        if !data_sectors.is_multiple_of(u64::from(sectors_per_cluster))
            || u64::from(sectors_per_fat) * (SECTOR_SIZE as u64 / 2) < cluster_count + 2
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            device,
            sectors_per_cluster,
            fat_start,
            sectors_per_fat,
            fat_count: fats,
            root_start,
            root_entries,
            root_sectors,
            data_start,
            cluster_count: cluster_count as u32,
        })
    }

    pub fn entries(&mut self) -> Result<Vec<Entry>, Error<crate::BlockError>> {
        self.collect_directory(None)
    }

    pub fn directory_entries(
        &mut self,
        cluster: u16,
    ) -> Result<Vec<Entry>, Error<crate::BlockError>> {
        self.collect_directory(Some(cluster))
    }

    fn collect_directory(
        &mut self,
        cluster: Option<u16>,
    ) -> Result<Vec<Entry>, Error<crate::BlockError>> {
        let mut entries = Vec::new();
        self.visit_directory(cluster, |_, entry| {
            entries.push(entry);
            core::ops::ControlFlow::Continue(())
        })?;
        Ok(entries)
    }

    pub fn read_file_path(&mut self, path: &str) -> Result<Vec<u8>, Error<crate::BlockError>> {
        let entry = self.resolve_file(path)?;
        self.read_entry(entry)
    }

    pub fn lookup_entry(&mut self, path: &str) -> Result<Entry, Error<crate::BlockError>> {
        use core::ops::ControlFlow;
        let mut parent = None;
        let mut parts = path.split('/').filter(|part| !part.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let mut found = None;
            self.visit_directory(parent, |_, entry| {
                if entry.name.eq_ignore_ascii_case(part) {
                    found = Some(entry);
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })?;
            let entry = found.ok_or(Error::NotFound)?;
            if parts.peek().is_none() {
                return Ok(entry);
            }
            if entry.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            parent = Some(entry.cluster);
        }
        Err(Error::NotFound)
    }

    fn resolve_file(&mut self, path: &str) -> Result<Entry, Error<crate::BlockError>> {
        let entry = self.lookup_entry(path)?;
        if entry.kind != NodeKind::File {
            return Err(Error::NotFile);
        }
        Ok(entry)
    }

    pub fn open_file(&mut self, path: &str) -> Result<OpenFile, Error<crate::BlockError>> {
        let entry = self.resolve_file(path)?;
        if (entry.size != 0 || entry.cluster != 0)
            && (!(2..0xfff0).contains(&entry.cluster)
                || u32::from(entry.cluster) >= self.cluster_count + 2)
        {
            return Err(Error::Invalid);
        }
        Ok(OpenFile(entry))
    }

    pub fn read_open_at(
        &mut self,
        file: &OpenFile,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error<crate::BlockError>> {
        self.read_entry_at(&file.0, offset, out)
    }

    pub fn read_file(&mut self, name: &str) -> Result<Vec<u8>, Error<crate::BlockError>> {
        let entry = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == name)
            .ok_or(Error::NotFound)?;
        if entry.kind != NodeKind::File {
            return Err(Error::NotFile);
        }
        self.read_entry(entry)
    }

    fn read_entry(&mut self, entry: Entry) -> Result<Vec<u8>, Error<crate::BlockError>> {
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        if (entry.size as usize).div_ceil(cluster_bytes) > self.cluster_count as usize {
            return Err(Error::Invalid);
        }
        let mut out = vec![0; entry.size as usize];
        self.read_entry_at(&entry, 0, &mut out)?;
        Ok(out)
    }

    pub(crate) fn read_entry_at(
        &mut self,
        entry: &Entry,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error<crate::BlockError>> {
        if offset >= u64::from(entry.size) || out.is_empty() {
            return Ok(0);
        }
        let offset = offset as usize;
        let count = out.len().min(entry.size as usize - offset);
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut cluster = entry.cluster;
        let mut visited = vec![0u8; (self.cluster_count as usize).div_ceil(8)];
        let mut skip = offset;
        let mut written = 0;
        loop {
            if !(2..0xfff0).contains(&cluster) || u32::from(cluster) >= self.cluster_count + 2 {
                return Err(Error::Invalid);
            }
            let index = usize::from(cluster - 2);
            let mask = 1 << (index % 8);
            if visited[index / 8] & mask != 0 {
                return Err(Error::Invalid);
            }
            visited[index / 8] |= mask;
            let first =
                self.data_start + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
            while skip < cluster_bytes {
                let mut bytes = [0; SECTOR_SIZE];
                self.device
                    .read_sectors(first + (skip / SECTOR_SIZE) as u64, &mut bytes)
                    .map_err(Error::Io)?;
                let within = skip % SECTOR_SIZE;
                let take = (count - written).min(SECTOR_SIZE - within);
                out[written..written + take].copy_from_slice(&bytes[within..within + take]);
                written += take;
                if written == count {
                    return Ok(count);
                }
                skip += take;
            }
            skip -= cluster_bytes;
            cluster = self.next_cluster(cluster)?;
        }
    }

    pub(crate) fn entry_at_slot(&mut self, slot: u64) -> Result<Entry, Error<crate::BlockError>> {
        let sector = slot / 16;
        let end =
            self.data_start + u64::from(self.cluster_count) * u64::from(self.sectors_per_cluster);
        if sector < self.root_start
            || sector >= end
            || (sector < self.data_start
                && slot - self.root_start * 16 >= u64::from(self.root_entries))
        {
            return Err(Error::Invalid);
        }
        let mut bytes = [0; SECTOR_SIZE];
        self.device
            .read_sectors(sector, &mut bytes)
            .map_err(Error::Io)?;
        Self::decode_entry(&bytes.as_chunks::<32>().0[(slot % 16) as usize])?.ok_or(Error::NotFound)
    }

    fn decode_entry(raw: &[u8; 32]) -> Result<Option<Entry>, Error<crate::BlockError>> {
        if matches!(raw[0], 0 | 0xe5) || raw[11] & 0x08 != 0 || is_dot_entry(raw) {
            return Ok(None);
        }
        Ok(Some(Entry {
            name: short_name(&raw[..11]).ok_or(Error::Invalid)?,
            kind: if raw[11] & 0x10 != 0 {
                NodeKind::Directory
            } else {
                NodeKind::File
            },
            size: u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]),
            cluster: u16::from_le_bytes([raw[26], raw[27]]),
        }))
    }

    pub fn visit_directory(
        &mut self,
        mut cluster: Option<u16>,
        mut visit: impl FnMut(u64, Entry) -> core::ops::ControlFlow<()>,
    ) -> Result<(), Error<crate::BlockError>> {
        let mut visited = Vec::new();
        if cluster.is_some() {
            visited.resize((self.cluster_count as usize).div_ceil(8), 0u8);
        }
        loop {
            let (first, sectors) = if let Some(current) = cluster {
                if !(2..0xfff0).contains(&current) || u32::from(current) >= self.cluster_count + 2 {
                    return Err(Error::Invalid);
                }
                let index = usize::from(current - 2);
                let mask = 1 << (index % 8);
                if visited[index / 8] & mask != 0 {
                    return Err(Error::Invalid);
                }
                visited[index / 8] |= mask;
                let sectors = u64::from(self.sectors_per_cluster);
                (self.data_start + u64::from(current - 2) * sectors, sectors)
            } else {
                (self.root_start, self.root_sectors)
            };
            for sector in first..first + sectors {
                let mut bytes = [0; SECTOR_SIZE];
                self.device
                    .read_sectors(sector, &mut bytes)
                    .map_err(Error::Io)?;
                for (index, raw) in bytes.as_chunks::<32>().0.iter().enumerate() {
                    let slot = sector * 16 + index as u64;
                    if raw[0] == 0
                        || (cluster.is_none() && slot - first * 16 >= u64::from(self.root_entries))
                    {
                        return Ok(());
                    }
                    let Some(entry) = Self::decode_entry(raw)? else {
                        continue;
                    };
                    if visit(slot, entry).is_break() {
                        return Ok(());
                    }
                }
            }
            let Some(current) = cluster else {
                return Ok(());
            };
            let next = self.fat_value(current)?;
            if next >= 0xfff8 {
                return Ok(());
            }
            cluster = Some(next);
        }
    }

    fn next_cluster(&mut self, cluster: u16) -> Result<u16, Error<crate::BlockError>> {
        let offset = u64::from(cluster) * 2;
        let sector = self.fat_start + offset / 512;
        if sector >= self.fat_start + u64::from(self.sectors_per_fat) {
            return Err(Error::Invalid);
        }
        let within = (offset % 512) as usize;
        let mut buf = [0; 512];
        self.device
            .read_sectors(sector, &mut buf)
            .map_err(Error::Io)?;
        if within + 1 >= buf.len() {
            return Err(Error::Invalid);
        }
        let next = u16::from_le_bytes([buf[within], buf[within + 1]]);
        if next >= 0xfff8 {
            return Err(Error::Invalid);
        }
        Ok(next)
    }

    fn fat_value(&mut self, cluster: u16) -> Result<u16, Error<crate::BlockError>> {
        let offset = u64::from(cluster) * 2;
        let sector = self.fat_start + offset / 512;
        if sector >= self.fat_start + u64::from(self.sectors_per_fat) {
            return Err(Error::Invalid);
        }
        let within = (offset % 512) as usize;
        let mut buf = [0; 512];
        self.device
            .read_sectors(sector, &mut buf)
            .map_err(Error::Io)?;
        Ok(u16::from_le_bytes([buf[within], buf[within + 1]]))
    }
}

impl<D: BlockDevice> ReadOnlyFilesystem for Fat16<D> {
    type Error = Error<crate::BlockError>;

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Self::Error> {
        self.read_file_path(path)
    }

    fn read_file_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let entry = self.resolve_file(path)?;
        self.read_entry_at(&entry, offset, out)
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<ProviderDirEntry>, Self::Error> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok(self
                .entries()?
                .into_iter()
                .map(|entry| ProviderDirEntry {
                    name: entry.name,
                    kind: entry.kind,
                    size: u64::from(entry.size),
                })
                .collect::<Vec<_>>());
        }
        let entry = self.lookup_entry(path)?;
        if entry.kind != NodeKind::Directory {
            return Err(Error::NotFile);
        }
        Ok(self
            .directory_entries(entry.cluster)?
            .into_iter()
            .map(|entry| ProviderDirEntry {
                name: entry.name,
                kind: entry.kind,
                size: u64::from(entry.size),
            })
            .collect::<Vec<_>>())
    }

    fn statfs(&mut self) -> Result<ProviderStats, Self::Error> {
        let mut free_blocks = 0;
        let end = (self.cluster_count + 2).min(0xfff0) as usize;
        let mut batch = [0; 4096];
        for base in (0..end).step_by(batch.len() / 2) {
            let entries = (end - base).min(batch.len() / 2);
            let bytes = (entries * 2).next_multiple_of(SECTOR_SIZE);
            self.device
                .read_sectors(
                    self.fat_start + (base * 2 / SECTOR_SIZE) as u64,
                    &mut batch[..bytes],
                )
                .map_err(Error::Io)?;
            for (index, value) in batch[..entries * 2].as_chunks::<2>().0.iter().enumerate() {
                if base + index >= 2 && *value == [0, 0] {
                    free_blocks += 1;
                }
            }
        }
        Ok(ProviderStats {
            block_size: (u32::from(self.sectors_per_cluster) * SECTOR_SIZE as u32),
            blocks: u64::from(self.cluster_count),
            free_blocks,
        })
    }
}

impl<D: BlockDeviceWrite> Fat16<D> {
    pub fn rename_path(&mut self, from: &str, to: &str) -> Result<(), Error<crate::BlockError>> {
        let mut source = from
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let mut target = to
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let source_name = source.pop().ok_or(Error::NotFound)?;
        let target_name = target.pop().ok_or(Error::Invalid)?;
        let short = encode_short_name(target_name).ok_or(Error::Invalid)?;
        if source != target {
            return self.rename_cross_directory(&source, source_name, &target, target_name, short);
        }
        if source.is_empty() {
            let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
            self.device
                .read_sectors(self.root_start, &mut root)
                .map_err(Error::Io)?;
            let entries = root.as_chunks_mut::<32>().0;
            let index = entries
                .iter()
                .position(|raw| {
                    raw[0] != 0
                        && raw[0] != 0xe5
                        && raw[11] != 0x0f
                        && short_name(&raw[..11]).as_deref() == Some(source_name)
                })
                .ok_or(Error::NotFound)?;
            if entries.iter().any(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(target_name)
            }) {
                return Err(Error::Invalid);
            }
            entries[index][..11].copy_from_slice(&short);
            self.device
                .write_sectors(self.root_start, &root)
                .map_err(Error::Io)?;
            return self.device.sync().map_err(Error::Io);
        }
        let mut directory = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == source[0])
            .ok_or(Error::NotFound)?;
        for component in source.iter().skip(1) {
            if directory.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            directory = self
                .directory_entries(directory.cluster)?
                .into_iter()
                .find(|entry| entry.name == *component)
                .ok_or(Error::NotFound)?;
        }
        if directory.kind != NodeKind::Directory {
            return Err(Error::NotFound);
        }
        let clusters = self.chain_clusters(directory.cluster)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut bytes = vec![0; clusters.len() * cluster_bytes];
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .read_sectors(
                    sector,
                    &mut bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        let entries = bytes.as_chunks_mut::<32>().0;
        let index = entries
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(source_name)
            })
            .ok_or(Error::NotFound)?;
        if entries.iter().any(|raw| {
            raw[0] != 0
                && raw[0] != 0xe5
                && raw[11] != 0x0f
                && short_name(&raw[..11]).as_deref() == Some(target_name)
        }) {
            return Err(Error::Invalid);
        }
        entries[index][..11].copy_from_slice(&short);
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .write_sectors(
                    sector,
                    &bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        self.device.sync().map_err(Error::Io)
    }

    fn rename_cross_directory(
        &mut self,
        source_parent: &[&str],
        source_name: &str,
        target_parent: &[&str],
        target_name: &str,
        short: [u8; 11],
    ) -> Result<(), Error<crate::BlockError>> {
        let source_cluster = self.resolve_directory_cluster(source_parent)?;
        let target_cluster = self.resolve_directory_cluster(target_parent)?;
        if source_cluster == target_cluster {
            return Err(Error::Invalid);
        }
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut source_bytes = self.read_directory_storage(source_cluster)?;
        let mut target_bytes = self.read_directory_storage(target_cluster)?;
        let source_entries = source_bytes.as_chunks_mut::<32>().0;
        let source_index = source_entries
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(source_name)
            })
            .ok_or(Error::NotFound)?;
        let moved = source_entries[source_index];
        let mut parent_update = None;
        if moved[11] & 0x10 != 0 {
            let child = u16::from_le_bytes([moved[26], moved[27]]);
            if target_parent.starts_with(source_parent)
                && target_parent.get(source_parent.len()) == Some(&source_name)
            {
                return Err(Error::Invalid);
            }
            self.chain_clusters(child)?;
            let sector =
                self.data_start + u64::from(child - 2) * u64::from(self.sectors_per_cluster);
            let mut header = [0; SECTOR_SIZE];
            self.device
                .read_sectors(sector, &mut header)
                .map_err(Error::Io)?;
            if header[..11] != *DOT
                || header[32..43] != *DOTDOT
                || header[11] != 0x10
                || header[43] != 0x10
                || header[26..28] != child.to_le_bytes()
                || header[58..60] != source_cluster.to_le_bytes()
            {
                return Err(Error::Invalid);
            }
            parent_update = Some((sector, header));
        }
        let target_entries = target_bytes.as_chunks_mut::<32>().0;
        if target_entries.iter().any(|raw| {
            raw[0] != 0
                && raw[0] != 0xe5
                && raw[11] != 0x0f
                && short_name(&raw[..11]).as_deref() == Some(target_name)
        }) {
            return Err(Error::Invalid);
        }
        let target_index = target_entries
            .iter()
            .position(|raw| raw[0] == 0 || raw[0] == 0xe5)
            .ok_or(Error::Invalid)?;
        let original_target = target_entries[target_index];
        target_entries[target_index] = moved;
        target_entries[target_index][..11].copy_from_slice(&short);
        source_entries[source_index][0] = 0xe5;
        let result = (|| {
            self.write_directory_storage(target_cluster, &target_bytes, cluster_bytes)?;
            if let Some((sector, mut header)) = parent_update {
                header[58..60].copy_from_slice(&target_cluster.to_le_bytes());
                self.device
                    .write_sectors(sector, &header)
                    .map_err(Error::Io)?;
            }
            self.write_directory_storage(source_cluster, &source_bytes, cluster_bytes)?;
            self.device.sync().map_err(Error::Io)
        })();
        if result.is_err() {
            source_bytes.as_chunks_mut::<32>().0[source_index] = moved;
            target_bytes.as_chunks_mut::<32>().0[target_index] = original_target;
            self.write_directory_storage(source_cluster, &source_bytes, cluster_bytes)?;
            if let Some((sector, header)) = parent_update {
                self.device
                    .write_sectors(sector, &header)
                    .map_err(Error::Io)?;
            }
            self.write_directory_storage(target_cluster, &target_bytes, cluster_bytes)?;
            self.device.sync().map_err(Error::Io)?;
        }
        result
    }

    fn resolve_directory_cluster(
        &mut self,
        parts: &[&str],
    ) -> Result<u16, Error<crate::BlockError>> {
        if parts.is_empty() {
            return Err(Error::Invalid);
        }
        let mut entry = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == parts[0])
            .ok_or(Error::NotFound)?;
        for part in &parts[1..] {
            if entry.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            entry = self
                .directory_entries(entry.cluster)?
                .into_iter()
                .find(|child| child.name == *part)
                .ok_or(Error::NotFound)?;
        }
        if entry.kind != NodeKind::Directory {
            return Err(Error::NotFound);
        }
        Ok(entry.cluster)
    }

    fn read_directory_storage(&mut self, start: u16) -> Result<Vec<u8>, Error<crate::BlockError>> {
        let clusters = self.chain_clusters(start)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut bytes = vec![0; clusters.len() * cluster_bytes];
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .read_sectors(
                    sector,
                    &mut bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        Ok(bytes)
    }

    fn write_directory_storage(
        &mut self,
        start: u16,
        bytes: &[u8],
        cluster_bytes: usize,
    ) -> Result<(), Error<crate::BlockError>> {
        let clusters = self.chain_clusters(start)?;
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .write_sectors(
                    sector,
                    &bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        Ok(())
    }

    pub fn create_root_directory(&mut self, name: &str) -> Result<(), Error<crate::BlockError>> {
        let short = encode_short_name(name).ok_or(Error::Invalid)?;
        if self.entries()?.iter().any(|entry| entry.name == name) {
            return Err(Error::Invalid);
        }
        let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
        self.device
            .read_sectors(self.root_start, &mut root)
            .map_err(Error::Io)?;
        let slot = root
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| raw[0] == 0 || raw[0] == 0xe5)
            .ok_or(Error::Invalid)?;
        let cluster = self.find_free_cluster()?;
        self.write_fat_entry(cluster, 0xffff)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let sector = self.data_start + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
        let block = directory_block(cluster_bytes, cluster, 0);
        if let Err(error) = self.device.write_sectors(sector, &block) {
            let _ = self.write_fat_entry(cluster, 0);
            return Err(Error::Io(error));
        }
        let raw = &mut root.as_chunks_mut::<32>().0[slot];
        raw.fill(0);
        raw[..11].copy_from_slice(&short);
        raw[11] = 0x10;
        raw[26..28].copy_from_slice(&cluster.to_le_bytes());
        raw[28..32].copy_from_slice(&0u32.to_le_bytes());
        if let Err(error) = self.device.write_sectors(self.root_start, &root) {
            let _ = self.write_fat_entry(cluster, 0);
            return Err(Error::Io(error));
        }
        self.device.sync().map_err(Error::Io)
    }

    pub fn create_directory_path(&mut self, path: &str) -> Result<(), Error<crate::BlockError>> {
        let mut parts = path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let name = parts.pop().ok_or(Error::Invalid)?;
        if parts.is_empty() {
            return self.create_root_directory(name);
        }
        let first = parts.remove(0);
        let mut parent = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == first)
            .ok_or(Error::NotFound)?;
        for component in parts {
            if parent.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            parent = self
                .directory_entries(parent.cluster)?
                .into_iter()
                .find(|entry| entry.name == component)
                .ok_or(Error::NotFound)?;
        }
        if parent.kind != NodeKind::Directory {
            return Err(Error::NotFile);
        }
        self.create_directory_in(parent.cluster, name)
    }

    fn create_directory_in(
        &mut self,
        directory_cluster: u16,
        name: &str,
    ) -> Result<(), Error<crate::BlockError>> {
        let short = encode_short_name(name).ok_or(Error::Invalid)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut clusters = self.chain_clusters(directory_cluster)?;
        let mut bytes = self.read_directory_storage(directory_cluster)?;
        if bytes.as_chunks::<32>().0.iter().any(|raw| {
            raw[0] != 0
                && raw[0] != 0xe5
                && raw[11] != 0x0f
                && short_name(&raw[..11]).as_deref() == Some(name)
        }) {
            return Err(Error::Invalid);
        }
        let mut slot = bytes
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| raw[0] == 0 || raw[0] == 0xe5);
        if slot.is_none() {
            let last = *clusters.last().ok_or(Error::Invalid)?;
            let grown = self.find_free_cluster()?;
            self.write_fat_entry(last, grown)?;
            self.write_fat_entry(grown, 0xffff)?;
            let sector =
                self.data_start + u64::from(grown - 2) * u64::from(self.sectors_per_cluster);
            if let Err(error) = self.device.write_sectors(sector, &vec![0; cluster_bytes]) {
                let _ = self.write_fat_entry(last, 0xffff);
                let _ = self.write_fat_entry(grown, 0);
                return Err(Error::Io(error));
            }
            clusters.push(grown);
            bytes.resize(bytes.len() + cluster_bytes, 0);
            slot = Some(bytes.len() / 32 - cluster_bytes / 32);
        }
        let slot = slot.ok_or(Error::Invalid)?;
        let child = self.find_free_cluster()?;
        self.write_fat_entry(child, 0xffff)?;
        let sector = self.data_start + u64::from(child - 2) * u64::from(self.sectors_per_cluster);
        let block = directory_block(cluster_bytes, child, directory_cluster);
        if let Err(error) = self.device.write_sectors(sector, &block) {
            let _ = self.write_fat_entry(child, 0);
            return Err(Error::Io(error));
        }
        let raw = &mut bytes.as_chunks_mut::<32>().0[slot];
        raw.fill(0);
        raw[..11].copy_from_slice(&short);
        raw[11] = 0x10;
        raw[26..28].copy_from_slice(&child.to_le_bytes());
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            if let Err(error) = self.device.write_sectors(
                sector,
                &bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
            ) {
                let _ = self.write_fat_entry(child, 0);
                return Err(Error::Io(error));
            }
        }
        self.device.sync().map_err(Error::Io)
    }

    pub fn create_file_path(
        &mut self,
        path: &str,
        data: &[u8],
    ) -> Result<(), Error<crate::BlockError>> {
        let mut parts = path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let name = parts.pop().ok_or(Error::Invalid)?;
        if parts.is_empty() {
            return self.create_root_file(name, data);
        }
        let first = parts.remove(0);
        let mut directory = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == first)
            .ok_or(Error::NotFound)?;
        for component in parts {
            if directory.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            directory = self
                .directory_entries(directory.cluster)?
                .into_iter()
                .find(|entry| entry.name == component)
                .ok_or(Error::NotFound)?;
        }
        if directory.kind != NodeKind::Directory {
            return Err(Error::NotFile);
        }
        self.create_in_directory(directory.cluster, name, data)
    }

    fn create_in_directory(
        &mut self,
        directory_cluster: u16,
        name: &str,
        data: &[u8],
    ) -> Result<(), Error<crate::BlockError>> {
        let short = encode_short_name(name).ok_or(Error::Invalid)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        if data.len() > cluster_bytes {
            return Err(Error::Invalid);
        }
        let mut clusters = self.chain_clusters(directory_cluster)?;
        let mut directory_data = vec![0; clusters.len() * cluster_bytes];
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .read_sectors(
                    sector,
                    &mut directory_data[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        if directory_data.as_chunks::<32>().0.iter().any(|raw| {
            raw[0] != 0
                && raw[0] != 0xe5
                && raw[11] != 0x0f
                && short_name(&raw[..11]).as_deref() == Some(name)
        }) {
            return Err(Error::Invalid);
        }
        let mut slot = directory_data
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| raw[0] == 0 || raw[0] == 0xe5);
        let mut grown_cluster = None;
        if slot.is_none() {
            let new_cluster = self.find_free_cluster()?;
            let last = *clusters.last().ok_or(Error::Invalid)?;
            self.write_fat_entry(last, new_cluster)?;
            if let Err(error) = self.write_fat_entry(new_cluster, 0xffff) {
                let _ = self.write_fat_entry(last, 0xffff);
                return Err(error);
            }
            let sector =
                self.data_start + u64::from(new_cluster - 2) * u64::from(self.sectors_per_cluster);
            if let Err(error) = self.device.write_sectors(sector, &vec![0; cluster_bytes]) {
                let _ = self.write_fat_entry(last, 0xffff);
                let _ = self.write_fat_entry(new_cluster, 0);
                return Err(Error::Io(error));
            }
            clusters.push(new_cluster);
            directory_data.resize(directory_data.len() + cluster_bytes, 0);
            slot = Some(directory_data.len() / 32 - cluster_bytes / 32);
            grown_cluster = Some((last, new_cluster));
        }
        let slot = slot.ok_or(Error::Invalid)?;
        let cluster = self.find_free_cluster()?;
        self.write_fat_entry(cluster, 0xffff)?;
        let data_sector =
            self.data_start + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
        let mut block = vec![0; cluster_bytes];
        block[..data.len()].copy_from_slice(data);
        if let Err(error) = self.device.write_sectors(data_sector, &block) {
            let _ = self.write_fat_entry(cluster, 0);
            if let Some((last, grown)) = grown_cluster {
                let _ = self.write_fat_entry(last, 0xffff);
                let _ = self.write_fat_entry(grown, 0);
            }
            return Err(Error::Io(error));
        }
        let raw = &mut directory_data.as_chunks_mut::<32>().0[slot];
        raw[..11].copy_from_slice(&short);
        raw[11] = 0x20;
        raw[26..28].copy_from_slice(&cluster.to_le_bytes());
        raw[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
        for (index, directory_cluster) in clusters.iter().enumerate() {
            let sector = self.data_start
                + u64::from(*directory_cluster - 2) * u64::from(self.sectors_per_cluster);
            if let Err(error) = self.device.write_sectors(
                sector,
                &directory_data[index * cluster_bytes..(index + 1) * cluster_bytes],
            ) {
                let _ = self.write_fat_entry(cluster, 0);
                if let Some((last, grown)) = grown_cluster {
                    let _ = self.write_fat_entry(last, 0xffff);
                    let _ = self.write_fat_entry(grown, 0);
                }
                return Err(Error::Io(error));
            }
        }
        self.device.sync().map_err(Error::Io)
    }

    fn chain_clusters(&mut self, start: u16) -> Result<Vec<u16>, Error<crate::BlockError>> {
        let mut clusters = Vec::new();
        let mut cluster = start;
        let mut visited = vec![false; self.cluster_count as usize];
        loop {
            if cluster < 2 || u32::from(cluster) >= self.cluster_count + 2 {
                return Err(Error::Invalid);
            }
            let index = usize::from(cluster - 2);
            if visited[index] {
                return Err(Error::Invalid);
            }
            visited[index] = true;
            clusters.push(cluster);
            let next = self.read_fat_entry(cluster)?;
            if next >= 0xfff8 {
                return Ok(clusters);
            }
            cluster = next;
        }
    }

    pub fn delete_root_file(&mut self, name: &str) -> Result<(), Error<crate::BlockError>> {
        let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
        self.device
            .read_sectors(self.root_start, &mut root)
            .map_err(Error::Io)?;
        let entry_index = root
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(name)
            })
            .ok_or(Error::NotFound)?;
        let raw = &root.as_chunks::<32>().0[entry_index];
        if raw[11] & 0x10 != 0 {
            return Err(Error::NotFile);
        }
        let start = u16::from_le_bytes([raw[26], raw[27]]);
        let mut chain = Vec::new();
        let mut cluster = start;
        let mut visited = vec![false; self.cluster_count as usize];
        loop {
            if cluster < 2 || u32::from(cluster) >= self.cluster_count + 2 {
                return Err(Error::Invalid);
            }
            let index = usize::from(cluster - 2);
            if visited[index] {
                return Err(Error::Invalid);
            }
            visited[index] = true;
            chain.push(cluster);
            let next = self.read_fat_entry(cluster)?;
            if next >= 0xfff8 {
                break;
            }
            cluster = next;
        }
        let old_fat = chain
            .iter()
            .map(|cluster| self.read_fat_entry(*cluster).map(|value| (*cluster, value)))
            .collect::<Result<Vec<_>, _>>()?;
        for (cluster, _) in &old_fat {
            if let Err(error) = self.write_fat_entry(*cluster, 0) {
                self.restore_fat_entries(&old_fat);
                return Err(error);
            }
        }
        root[entry_index * 32] = 0xe5;
        if let Err(error) = self.device.write_sectors(self.root_start, &root) {
            self.restore_fat_entries(&old_fat);
            return Err(Error::Io(error));
        }
        self.device.sync().map_err(Error::Io)
    }

    pub fn delete_root_directory(&mut self, name: &str) -> Result<(), Error<crate::BlockError>> {
        let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
        self.device
            .read_sectors(self.root_start, &mut root)
            .map_err(Error::Io)?;
        let entry_index = root
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(name)
            })
            .ok_or(Error::NotFound)?;
        let raw = &root.as_chunks::<32>().0[entry_index];
        if raw[11] & 0x10 == 0 {
            return Err(Error::NotFile);
        }
        let start = u16::from_le_bytes([raw[26], raw[27]]);
        if !self.directory_entries(start)?.is_empty() {
            return Err(Error::Invalid);
        }
        let chain = self.chain_clusters(start)?;
        let old_fat = chain
            .iter()
            .map(|cluster| self.read_fat_entry(*cluster).map(|value| (*cluster, value)))
            .collect::<Result<Vec<_>, _>>()?;
        for (cluster, _) in &old_fat {
            if let Err(error) = self.write_fat_entry(*cluster, 0) {
                self.restore_fat_entries(&old_fat);
                return Err(error);
            }
        }
        root[entry_index * 32] = 0xe5;
        if let Err(error) = self.device.write_sectors(self.root_start, &root) {
            self.restore_fat_entries(&old_fat);
            return Err(Error::Io(error));
        }
        self.device.sync().map_err(Error::Io)
    }

    pub fn delete_directory_path(&mut self, path: &str) -> Result<(), Error<crate::BlockError>> {
        let mut parts = path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let name = parts.pop().ok_or(Error::NotFound)?;
        if parts.is_empty() {
            return self.delete_root_directory(name);
        }
        let first = parts.remove(0);
        let mut parent = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == first)
            .ok_or(Error::NotFound)?;
        for component in parts {
            if parent.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            parent = self
                .directory_entries(parent.cluster)?
                .into_iter()
                .find(|entry| entry.name == component)
                .ok_or(Error::NotFound)?;
        }
        if parent.kind != NodeKind::Directory {
            return Err(Error::NotFound);
        }
        let clusters = self.chain_clusters(parent.cluster)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut bytes = vec![0; clusters.len() * cluster_bytes];
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            self.device
                .read_sectors(
                    sector,
                    &mut bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
                )
                .map_err(Error::Io)?;
        }
        let entry_index = bytes
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(name)
            })
            .ok_or(Error::NotFound)?;
        let raw = &bytes.as_chunks::<32>().0[entry_index];
        if raw[11] & 0x10 == 0 {
            return Err(Error::NotFile);
        }
        let start = u16::from_le_bytes([raw[26], raw[27]]);
        if !self.directory_entries(start)?.is_empty() {
            return Err(Error::Invalid);
        }
        let old_fat = self
            .chain_clusters(start)?
            .into_iter()
            .map(|cluster| self.read_fat_entry(cluster).map(|value| (cluster, value)))
            .collect::<Result<Vec<_>, _>>()?;
        for (cluster, _) in &old_fat {
            if let Err(error) = self.write_fat_entry(*cluster, 0) {
                self.restore_fat_entries(&old_fat);
                return Err(error);
            }
        }
        bytes[entry_index * 32] = 0xe5;
        for (index, cluster) in clusters.iter().enumerate() {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            if let Err(error) = self.device.write_sectors(
                sector,
                &bytes[index * cluster_bytes..(index + 1) * cluster_bytes],
            ) {
                self.restore_fat_entries(&old_fat);
                return Err(Error::Io(error));
            }
        }
        self.device.sync().map_err(Error::Io)
    }

    pub fn create_root_file(
        &mut self,
        name: &str,
        data: &[u8],
    ) -> Result<(), Error<crate::BlockError>> {
        let short = encode_short_name(name).ok_or(Error::Invalid)?;
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        if data.len() > cluster_bytes || self.entries()?.iter().any(|entry| entry.name == name) {
            return Err(Error::Invalid);
        }
        let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
        self.device
            .read_sectors(self.root_start, &mut root)
            .map_err(Error::Io)?;
        let slot = root
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| raw[0] == 0 || raw[0] == 0xe5)
            .ok_or(Error::Invalid)?;
        let cluster = self.find_free_cluster()?;
        self.write_fat_entry(cluster, 0xffff)?;
        let sector = self.data_start + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
        let mut block = vec![0; cluster_bytes];
        block[..data.len()].copy_from_slice(data);
        self.device.write_sectors(sector, &block).map_err(|error| {
            let _ = self.write_fat_entry(cluster, 0);
            Error::Io(error)
        })?;
        let raw = &mut root.as_chunks_mut::<32>().0[slot];
        raw[..11].copy_from_slice(&short);
        raw[11] = 0x20;
        raw[26..28].copy_from_slice(&cluster.to_le_bytes());
        raw[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.device
            .write_sectors(self.root_start, &root)
            .map_err(|error| {
                let _ = self.write_fat_entry(cluster, 0);
                Error::Io(error)
            })?;
        self.device.sync().map_err(Error::Io)
    }

    pub fn append_root_file(
        &mut self,
        name: &str,
        data: &[u8],
    ) -> Result<usize, Error<crate::BlockError>> {
        let mut root = vec![0; self.root_sectors as usize * SECTOR_SIZE];
        self.device
            .read_sectors(self.root_start, &mut root)
            .map_err(Error::Io)?;
        let entry_index = root
            .as_chunks::<32>()
            .0
            .iter()
            .position(|raw| {
                raw[0] != 0
                    && raw[0] != 0xe5
                    && raw[11] != 0x0f
                    && short_name(&raw[..11]).as_deref() == Some(name)
            })
            .ok_or(Error::NotFound)?;
        let raw = &root.as_chunks::<32>().0[entry_index];
        if raw[11] & 0x10 != 0 {
            return Err(Error::NotFile);
        }
        let old_size = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]) as usize;
        let start = u16::from_le_bytes([raw[26], raw[27]]);
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        if data.len() > cluster_bytes || old_size.checked_add(data.len()).is_none() {
            return Err(Error::Invalid);
        }
        let needed = old_size.div_ceil(cluster_bytes);
        let new_size = old_size + data.len();
        if new_size.div_ceil(cluster_bytes) > needed + 1 {
            return Err(Error::Invalid);
        }
        let mut chain = vec![start];
        while chain.len() < needed {
            chain.push(self.read_fat_entry(*chain.last().unwrap())?);
        }
        if new_size.div_ceil(cluster_bytes) > needed {
            let free = self.find_free_cluster()?;
            self.write_fat_entry(*chain.last().unwrap(), free)?;
            self.write_fat_entry(free, 0xffff)?;
            chain.push(free);
        }
        let mut offset = old_size;
        for cluster in chain.iter().skip(needed.saturating_sub(1)) {
            let sector =
                self.data_start + u64::from(*cluster - 2) * u64::from(self.sectors_per_cluster);
            let mut block = vec![0; cluster_bytes];
            self.device
                .read_sectors(sector, &mut block)
                .map_err(Error::Io)?;
            let source = offset - old_size;
            let count = (data.len() - source).min(cluster_bytes - (offset % cluster_bytes));
            block[offset % cluster_bytes..offset % cluster_bytes + count]
                .copy_from_slice(&data[source..source + count]);
            self.device
                .write_sectors(sector, &block)
                .map_err(Error::Io)?;
            offset += count;
        }
        let size = (new_size as u32).to_le_bytes();
        let dir_offset = entry_index * 32 + 28;
        root[dir_offset..dir_offset + 4].copy_from_slice(&size);
        self.device
            .write_sectors(self.root_start, &root)
            .map_err(Error::Io)?;
        self.device.sync().map_err(Error::Io)?;
        Ok(data.len())
    }

    fn read_fat_entry(&mut self, cluster: u16) -> Result<u16, Error<crate::BlockError>> {
        let offset = u64::from(cluster) * 2;
        let mut sector = [0; 512];
        self.device
            .read_sectors(self.fat_start + offset / 512, &mut sector)
            .map_err(Error::Io)?;
        Ok(u16::from_le_bytes([
            sector[(offset % 512) as usize],
            sector[(offset % 512) as usize + 1],
        ]))
    }

    fn find_free_cluster(&mut self) -> Result<u16, Error<crate::BlockError>> {
        for cluster in 2..(self.cluster_count as u16 + 2) {
            if self.read_fat_entry(cluster)? == 0 {
                return Ok(cluster);
            }
        }
        Err(Error::Invalid)
    }

    fn write_fat_entry(
        &mut self,
        cluster: u16,
        value: u16,
    ) -> Result<(), Error<crate::BlockError>> {
        let offset = u64::from(cluster) * 2;
        let mut sector = [0; 512];
        for copy in 0..self.fat_count {
            let lba =
                self.fat_start + u64::from(copy) * u64::from(self.sectors_per_fat) + offset / 512;
            self.device
                .read_sectors(lba, &mut sector)
                .map_err(Error::Io)?;
            let at = (offset % 512) as usize;
            sector[at..at + 2].copy_from_slice(&value.to_le_bytes());
            self.device.write_sectors(lba, &sector).map_err(Error::Io)?;
        }
        Ok(())
    }

    fn restore_fat_entries(&mut self, entries: &[(u16, u16)]) {
        for (cluster, value) in entries {
            let _ = self.write_fat_entry(*cluster, *value);
        }
    }

    pub fn write_file_path(
        &mut self,
        path: &str,
        offset: usize,
        data: &[u8],
    ) -> Result<usize, Error<crate::BlockError>> {
        let mut components = path.split('/').filter(|part| !part.is_empty());
        let first = components.next().ok_or(Error::NotFound)?;
        let mut entry = self
            .entries()?
            .into_iter()
            .find(|entry| entry.name == first)
            .ok_or(Error::NotFound)?;
        for component in components {
            if entry.kind != NodeKind::Directory {
                return Err(Error::NotFound);
            }
            entry = self
                .directory_entries(entry.cluster)?
                .into_iter()
                .find(|child| child.name == component)
                .ok_or(Error::NotFound)?;
        }
        if entry.kind != NodeKind::File
            || offset
                .checked_add(data.len())
                .is_none_or(|end| end > entry.size as usize)
        {
            return Err(Error::NotFile);
        }
        let cluster_bytes = usize::from(self.sectors_per_cluster) * SECTOR_SIZE;
        let mut cluster = entry.cluster;
        let remaining = data;
        let mut file_offset = 0usize;
        while !remaining.is_empty() {
            let next = if file_offset + cluster_bytes < entry.size as usize {
                Some(self.next_cluster(cluster)?)
            } else {
                None
            };
            let cluster_end = file_offset + cluster_bytes;
            let write_start = offset.saturating_sub(file_offset);
            let write_end = (offset + data.len())
                .min(cluster_end)
                .saturating_sub(file_offset);
            if write_start < write_end {
                let sector =
                    self.data_start + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster);
                let mut block = vec![0; cluster_bytes];
                self.device
                    .read_sectors(sector, &mut block)
                    .map_err(Error::Io)?;
                let source_start = file_offset + write_start - offset;
                block[write_start..write_end]
                    .copy_from_slice(&data[source_start..source_start + write_end - write_start]);
                self.device
                    .write_sectors(sector, &block)
                    .map_err(Error::Io)?;
            }
            file_offset = cluster_end;
            if let Some(next) = next {
                cluster = next;
            } else {
                break;
            }
        }
        self.device.sync().map_err(Error::Io)?;
        Ok(data.len())
    }
}

const DOT: &[u8; 11] = b".          ";
const DOTDOT: &[u8; 11] = b"..         ";

fn directory_block(size: usize, child: u16, parent: u16) -> Vec<u8> {
    let mut block = vec![0; size];
    for (raw, (name, cluster)) in block
        .as_chunks_mut::<32>()
        .0
        .iter_mut()
        .zip([(DOT, child), (DOTDOT, parent)])
    {
        raw[..11].copy_from_slice(name);
        raw[11] = 0x10;
        raw[26..28].copy_from_slice(&cluster.to_le_bytes());
    }
    block
}

fn is_dot_entry(raw: &[u8; 32]) -> bool {
    raw[11] & 0x10 != 0 && (raw[..11] == *DOT || raw[..11] == *DOTDOT)
}

fn short_name(raw: &[u8]) -> Option<String> {
    if raw == DOT || raw == DOTDOT {
        return None;
    }
    let base = core::str::from_utf8(&raw[..8]).ok()?.trim_end_matches(' ');
    let ext = core::str::from_utf8(&raw[8..11])
        .ok()?
        .trim_end_matches(' ');
    if base.is_empty() || base.contains(['/', '\0']) || ext.contains(['/', '\0']) {
        return None;
    }
    if ext.is_empty() {
        Some(base.into())
    } else {
        let mut name = String::from(base);
        name.push('.');
        name.push_str(ext);
        Some(name)
    }
}

fn encode_short_name(name: &str) -> Option<[u8; 11]> {
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    if base.is_empty()
        || base.len() > 8
        || ext.len() > 3
        || !base.bytes().all(valid_short_byte)
        || !ext.bytes().all(valid_short_byte)
    {
        return None;
    }
    let mut raw = [b' '; 11];
    raw[..base.len()].copy_from_slice(base.as_bytes());
    raw[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    Some(raw)
}

fn valid_short_byte(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit() || b"_$%'-_@~`!(){}^#&".contains(&byte)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::vec;

    struct Disk(Vec<u8>);
    impl BlockDevice for Disk {
        fn sector_count(&self) -> u64 {
            (self.0.len() / SECTOR_SIZE) as u64
        }
        fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), crate::BlockError> {
            let start = sector as usize * SECTOR_SIZE;
            let end = start + out.len();
            out.copy_from_slice(
                self.0
                    .get(start..end)
                    .ok_or(crate::BlockError::OutOfBounds)?,
            );
            Ok(())
        }
    }
    impl BlockDeviceWrite for Disk {
        fn write_sectors(&mut self, sector: u64, data: &[u8]) -> Result<(), crate::BlockError> {
            let start = sector as usize * SECTOR_SIZE;
            let end = start + data.len();
            self.0
                .get_mut(start..end)
                .ok_or(crate::BlockError::OutOfBounds)?
                .copy_from_slice(data);
            Ok(())
        }
        fn sync(&mut self) -> Result<(), crate::BlockError> {
            Ok(())
        }
    }

    fn image() -> Disk {
        let total = 4120usize;
        let mut bytes = vec![0; total * 512];
        bytes[11..13].copy_from_slice(&512u16.to_le_bytes());
        bytes[13] = 1;
        bytes[14..16].copy_from_slice(&1u16.to_le_bytes());
        bytes[16] = 1;
        bytes[17..19].copy_from_slice(&16u16.to_le_bytes());
        bytes[19..21].copy_from_slice(&(total as u16).to_le_bytes());
        bytes[22..24].copy_from_slice(&32u16.to_le_bytes());
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        let fat = 512;
        bytes[fat..fat + 2].copy_from_slice(&0xfff8u16.to_le_bytes());
        bytes[fat + 2..fat + 4].copy_from_slice(&0xffffu16.to_le_bytes());
        bytes[fat + 4..fat + 6].copy_from_slice(&3u16.to_le_bytes());
        bytes[fat + 6..fat + 8].copy_from_slice(&0xffffu16.to_le_bytes());
        let root = 33 * 512;
        bytes[root..root + 11].copy_from_slice(b"README  TXT");
        bytes[root + 11] = 0x20;
        bytes[root + 26..root + 28].copy_from_slice(&2u16.to_le_bytes());
        bytes[root + 28..root + 32].copy_from_slice(&513u32.to_le_bytes());
        bytes[root + 32..root + 43].copy_from_slice(b"DIR        ");
        bytes[root + 32 + 11] = 0x10;
        bytes[root + 32 + 26..root + 32 + 28].copy_from_slice(&4u16.to_le_bytes());
        let data = 34 * 512;
        bytes[data..data + 512].fill(b'A');
        bytes[data + 512..data + 513].fill(b'B');
        let subdir = 36 * 512;
        bytes[subdir..subdir + 11].copy_from_slice(b"INNER   TXT");
        bytes[subdir + 11] = 0x20;
        bytes[subdir + 26..subdir + 28].copy_from_slice(&5u16.to_le_bytes());
        bytes[subdir + 28..subdir + 32].copy_from_slice(&3u32.to_le_bytes());
        bytes[512 + 8..512 + 10].copy_from_slice(&5u16.to_le_bytes());
        bytes[512 + 10..512 + 12].copy_from_slice(&0xffffu16.to_le_bytes());
        bytes[37 * 512..37 * 512 + 3].copy_from_slice(b"sub");
        Disk(bytes)
    }

    #[test]
    fn statfs_batches_fat_sectors_and_excludes_reserved_and_padding_entries() {
        struct RecordingDisk(Disk, Vec<(u64, usize)>);
        impl BlockDevice for RecordingDisk {
            fn sector_count(&self) -> u64 {
                self.0.sector_count()
            }
            fn read_sectors(
                &mut self,
                sector: u64,
                out: &mut [u8],
            ) -> Result<(), crate::BlockError> {
                self.1.push((sector, out.len()));
                self.0.read_sectors(sector, out)
            }
        }
        let mut disk = image();
        disk.0[512..516].fill(0);
        disk.0[19..21].copy_from_slice(&4130u16.to_le_bytes());
        disk.0.resize(4130 * SECTOR_SIZE, 0);
        let mut disk = RecordingDisk(disk, Vec::new());
        let mut fs = crate::FilesystemProvider::mount_cached(&mut disk, 4).unwrap();
        let stats = fs.statfs().unwrap();
        assert_eq!((stats.blocks, stats.free_blocks), (4096, 4092));
        drop(fs);
        assert!(disk.1.ends_with(&[(1, 4096), (9, 4096), (17, 512)]));
    }

    #[test]
    fn directory_scan_bounds_reads_and_reports_physical_slots() {
        use core::ops::ControlFlow;
        struct SectorDisk(Disk, Vec<u64>);
        impl BlockDevice for SectorDisk {
            fn sector_count(&self) -> u64 {
                self.0.sector_count()
            }
            fn read_sectors(
                &mut self,
                sector: u64,
                out: &mut [u8],
            ) -> Result<(), crate::BlockError> {
                assert_eq!(out.len(), SECTOR_SIZE);
                self.1.push(sector);
                self.0.read_sectors(sector, out)
            }
        }
        let mut disk = image();
        disk.0[17..19].copy_from_slice(&145u16.to_le_bytes());
        disk.0[19..21].copy_from_slice(&4129u16.to_le_bytes());
        disk.0.resize(4129 * 512, 0);
        disk.0.copy_within(33 * 512..33 * 512 + 64, 42 * 512);
        disk.0[33 * 512..42 * 512].fill(0xe5);
        let mut fs = Fat16::mount(SectorDisk(disk, Vec::new())).unwrap();
        let mut slots = Vec::new();
        fs.visit_directory(None, |slot, entry| {
            slots.push((slot, entry.name));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(slots, [(42 * 16, "README.TXT".into())]);
        assert_eq!(fs.device.1, [0, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42]);
    }

    #[test]
    fn directory_scan_can_stop_before_a_cyclic_tail() {
        let mut disk = image();
        disk.0[36 * 512 + 32..37 * 512].fill(0xe5);
        disk.0[520..522].copy_from_slice(&4u16.to_le_bytes());
        let mut fs = Fat16::mount(disk).unwrap();
        fs.visit_directory(Some(4), |slot, _| {
            assert_eq!(slot, 36 * 16);
            core::ops::ControlFlow::Break(())
        })
        .unwrap();
        assert_eq!(fs.directory_entries(4), Err(Error::Invalid));
    }

    #[test]
    fn read_only_provider_exposes_files_and_directories_by_path() {
        let mut fs = Fat16::mount(image()).unwrap();
        assert_eq!(fs.read_file("README.TXT").unwrap().len(), 513);
        let mut out = [0; 20];
        assert_eq!(fs.read_file_at("README.TXT", 500, &mut out), Ok(13));
        assert_eq!(&out[..12], &[b'A'; 12]);
        assert_eq!(out[12], b'B');
        let entries = fs.read_dir("/").unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.name == "DIR"));
        assert_eq!(fs.read_dir("README.TXT"), Err(Error::NotFile));
    }

    #[test]
    fn mounts_lists_and_reads_fat16_file() {
        let mut fs = Fat16::mount(image()).unwrap();
        assert_eq!(fs.entries().unwrap()[0].name, "README.TXT");
        let data = fs.read_file("README.TXT").unwrap();
        assert_eq!(data.len(), 513);
        assert_eq!(data[0], b'A');
        assert_eq!(data[512], b'B');
        assert_eq!(fs.read_file_path("DIR/INNER.TXT").unwrap(), b"sub");
        assert!(matches!(
            fs.read_file_path("README.TXT/nope"),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn appends_with_a_new_cluster_and_updates_directory_size() {
        let mut fs = Fat16::mount(image()).unwrap();
        assert_eq!(fs.append_root_file("README.TXT", &[b'X'; 512]), Ok(512));
        let data = fs.read_file("README.TXT").unwrap();
        assert_eq!(data.len(), 1025);
        assert_eq!(&data[513..], &[b'X'; 512]);
        assert_eq!(fs.entries().unwrap()[0].size, 1025);
    }

    #[test]
    fn creates_single_cluster_root_file_with_short_name() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_file("NEW.BIN", b"new").unwrap();
        assert_eq!(fs.read_file("NEW.BIN").unwrap(), b"new");
        assert!(matches!(
            fs.create_root_file("bad-name.txt", b"x"),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            fs.create_root_file("README.TXT", b"x"),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn deletes_root_file_and_reclaims_clusters() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_file("NEW.BIN", b"new").unwrap();
        assert_eq!(fs.read_file("NEW.BIN").unwrap(), b"new");
        fs.delete_root_file("NEW.BIN").unwrap();
        assert!(matches!(fs.read_file("NEW.BIN"), Err(Error::NotFound)));
        fs.create_root_file("AGAIN.BIN", b"again").unwrap();
        assert_eq!(fs.read_file("AGAIN.BIN").unwrap(), b"again");
    }

    #[test]
    fn creates_file_inside_subdirectory() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_file_path("DIR/NEW.BIN", b"nested").unwrap();
        assert_eq!(fs.read_file_path("DIR/NEW.BIN").unwrap(), b"nested");
        assert!(matches!(
            fs.create_file_path("DIR/bad-name.txt", b"x"),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn creates_root_directory_and_files_inside_it() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_directory("NEW.DIR").unwrap();
        assert_eq!(
            fs.entries()
                .unwrap()
                .iter()
                .find(|entry| entry.name == "NEW.DIR")
                .unwrap()
                .kind,
            NodeKind::Directory
        );
        fs.create_file_path("NEW.DIR/INNER.BIN", b"inside").unwrap();
        assert_eq!(fs.read_file_path("NEW.DIR/INNER.BIN").unwrap(), b"inside");
        assert!(matches!(
            fs.create_root_directory("bad-name"),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            fs.create_root_directory("NEW.DIR"),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn deletes_only_empty_root_directories_and_reclaims_cluster() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_directory("EMPTY.DIR").unwrap();
        fs.delete_root_directory("EMPTY.DIR").unwrap();
        assert!(
            !fs.entries()
                .unwrap()
                .iter()
                .any(|entry| entry.name == "EMPTY.DIR")
        );
        fs.create_root_directory("AGAIN.DIR").unwrap();
        assert!(
            fs.entries()
                .unwrap()
                .iter()
                .any(|entry| entry.name == "AGAIN.DIR")
        );
        fs.create_file_path("AGAIN.DIR/FILE.BIN", b"x").unwrap();
        assert!(matches!(
            fs.delete_root_directory("AGAIN.DIR"),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            fs.delete_root_directory("README.TXT"),
            Err(Error::NotFile)
        ));
    }

    #[test]
    fn deletes_empty_directory_inside_subdirectory() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_directory("PARENT.DIR").unwrap();
        fs.create_file_path("PARENT.DIR/CHILD.DIR", b"").unwrap();
        assert!(matches!(
            fs.delete_directory_path("PARENT.DIR/CHILD.DIR"),
            Err(Error::NotFile)
        ));
    }

    #[test]
    fn renames_root_and_subdirectory_entries() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.rename_path("README.TXT", "NOTICE.TXT").unwrap();
        assert_eq!(fs.read_file("NOTICE.TXT").unwrap().len(), 513);
        fs.create_root_directory("REN.DIR").unwrap();
        fs.create_file_path("REN.DIR/OLD.BIN", b"x").unwrap();
        fs.rename_path("REN.DIR/OLD.BIN", "REN.DIR/NEW.BIN")
            .unwrap();
        assert_eq!(fs.read_file_path("REN.DIR/NEW.BIN").unwrap(), b"x");
        assert!(matches!(
            fs.rename_path("REN.DIR/NEW.BIN", "REN.DIR/bad-name.txt"),
            Err(Error::Invalid)
        ));
        fs.create_root_directory("DEST.DIR").unwrap();
        fs.rename_path("REN.DIR/NEW.BIN", "DEST.DIR/MOVED.BIN")
            .unwrap();
        assert_eq!(fs.read_file_path("DEST.DIR/MOVED.BIN").unwrap(), b"x");
        assert!(matches!(
            fs.read_file_path("REN.DIR/NEW.BIN"),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn resolves_real_fat_paths_through_namespace_source() {
        let mut fs = Fat16::mount(image()).unwrap();
        let namespace = crate::Namespace::with_root("fat", true);
        let mut sources: [(&str, &mut dyn PathSource); 1] = [("fat", &mut fs)];
        let resolved = namespace
            .resolve_path("/DIR/INNER.TXT", &mut sources)
            .unwrap();
        assert_eq!(resolved.kind, NodeKind::File);
        assert_eq!(resolved.local_path, b"/DIR/INNER.TXT");
        assert_eq!(resolved.id, 36 * 16);
        assert_eq!(fs.entry_at_slot(resolved.id).unwrap().cluster, 5);
    }

    #[test]
    fn namespace_ids_distinguish_empty_files_and_root() {
        let mut disk = image();
        let start = 33 * 512 + 64;
        disk.0[start..start + 11].copy_from_slice(b"FIRST   TXT");
        disk.0[start + 32..start + 43].copy_from_slice(b"SECOND  TXT");
        let mut fs = Fat16::mount(disk).unwrap();
        let (first, _) = fs.lookup_child(0, b"first.txt").unwrap();
        let (second, _) = fs.lookup_child(0, b"SECOND.TXT").unwrap();
        assert_eq!((first, second), (33 * 16 + 2, 33 * 16 + 3));
        assert_eq!(
            fs.lookup_child(first, b"DIR"),
            Err(ResolveError::NotDirectory)
        );
        assert_eq!(fs.entry_at_slot(u64::MAX), Err(Error::Invalid));
        assert_eq!(fs.entry_at_slot(16), Err(Error::Invalid));
    }

    #[test]
    fn grows_subdirectory_when_entries_are_full() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_directory("GROW.DIR").unwrap();
        for index in 0..31 {
            fs.create_file_path(&format!("GROW.DIR/F{index:02}.BIN"), b"x")
                .unwrap();
        }
        fs.create_file_path("GROW.DIR/GROW.BIN", b"grown").unwrap();
        assert_eq!(fs.read_file_path("GROW.DIR/GROW.BIN").unwrap(), b"grown");
        let grow_cluster = fs
            .entries()
            .unwrap()
            .iter()
            .find(|e| e.name == "GROW.DIR")
            .unwrap()
            .cluster;
        assert!(
            fs.directory_entries(grow_cluster)
                .unwrap()
                .iter()
                .any(|entry| entry.name == "GROW.BIN")
        );
    }

    #[test]
    fn creates_nested_directories_by_path() {
        let mut fs = Fat16::mount(image()).unwrap();
        fs.create_root_directory("PARENT.DIR").unwrap();
        fs.create_directory_path("PARENT.DIR/CHILD.DIR").unwrap();
        fs.create_file_path("PARENT.DIR/CHILD.DIR/FILE.BIN", b"nested")
            .unwrap();
        assert_eq!(
            fs.read_file_path("PARENT.DIR/CHILD.DIR/FILE.BIN").unwrap(),
            b"nested"
        );
    }

    #[test]
    fn delete_rejects_directories_and_missing_files() {
        let mut fs = Fat16::mount(image()).unwrap();
        assert!(matches!(fs.delete_root_file("DIR"), Err(Error::NotFile)));
        assert!(matches!(
            fs.delete_root_file("MISSING.BIN"),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn range_reads_check_initial_skipped_and_repeated_clusters() {
        for invalid in [0u16, 1, 4088, 0xfff0, 0xfff7, 0xffff] {
            for (field, offset) in [(33 * 512 + 26, 0), (512 + 4, 512)] {
                let mut disk = image();
                disk.0[field..field + 2].copy_from_slice(&invalid.to_le_bytes());
                let mut fs = Fat16::mount(disk).unwrap();
                assert_eq!(
                    fs.read_file_at("README.TXT", offset, &mut [0]),
                    Err(Error::Invalid)
                );
            }
        }
        let mut disk = image();
        disk.0[516..518].copy_from_slice(&2u16.to_le_bytes());
        let mut fs = Fat16::mount(disk).unwrap();
        assert_eq!(fs.read_file_at("README.TXT", 511, &mut [0]), Ok(1));
        for (offset, len) in [(511, 2), (512, 1)] {
            assert_eq!(
                fs.read_file_at("README.TXT", offset, &mut [0; 2][..len]),
                Err(Error::Invalid)
            );
        }
        assert_eq!(fs.read_file_at("README.TXT", u64::MAX, &mut [0]), Ok(0));
    }

    #[test]
    fn rejects_bad_signature_and_broken_chain() {
        let mut bad = image();
        bad.0[511] = 0;
        assert!(matches!(Fat16::mount(bad), Err(Error::Invalid)));
        let mut bad_chain = image();
        bad_chain.0[512 + 4] = 0;
        bad_chain.0[512 + 5] = 0;
        let mut fs = Fat16::mount(bad_chain).unwrap();
        assert!(matches!(fs.read_file("README.TXT"), Err(Error::Invalid)));

        let mut truncated = image();
        truncated.0[13] = 2;
        assert!(matches!(Fat16::mount(truncated), Err(Error::Invalid)));
        let mut undersized_fat = image();
        undersized_fat.0[22..24].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(Fat16::mount(undersized_fat), Err(Error::Invalid)));

        let mut cycle = image();
        cycle.0[512 + 6..512 + 8].copy_from_slice(&2u16.to_le_bytes());
        cycle.0[33 * 512 + 28..33 * 512 + 32].copy_from_slice(&1536u32.to_le_bytes());
        let mut fs = Fat16::mount(cycle).unwrap();
        assert!(matches!(fs.read_file("README.TXT"), Err(Error::Invalid)));
    }
}
