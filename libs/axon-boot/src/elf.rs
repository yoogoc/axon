//! Static ELF64 load plan. Validate every program header before mapping any
//! segment. The caller supplies the machine ID and exclusive user VA limit.
use super::{Error, PAGE, size, u32_at, u64_at, word};

#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    pub base: u64,
    pub len: u64,
    pub prefix: usize,
    pub data: &'a [u8],
    pub writable: bool,
    pub executable: bool,
}
pub struct Elf<'a> {
    entry: u64,
    headers: &'a [u8],
    bytes: &'a [u8],
}
impl<'a> Elf<'a> {
    pub fn parse(bytes: &'a [u8], machine: u16, limit: u64) -> Result<Self, Error> {
        let half = |offset| word(bytes, offset).map(u16::from_le_bytes);
        if bytes.get(..7) != Some(b"\x7fELF\x02\x01\x01")
            || half(16)? != 2
            || half(18)? != machine
            || u32_at(bytes, 20)? != 1
            || half(52)? != 64
            || half(54)? != 56
        {
            return Err(Error::Elf);
        }
        let count = half(56)? as usize;
        let start = size(u64_at(bytes, 32)?)?;
        if count > 128 || start < 64 {
            return Err(Error::Elf);
        }
        let headers = bytes
            .get(start..start.checked_add(count * 56).ok_or(Error::Bounds)?)
            .ok_or(Error::Bounds)?;
        let entry = u64_at(bytes, 24)?;
        let mut end = PAGE as u64;
        let mut found = false;
        for h in headers.as_chunks::<56>().0 {
            match u32_at(h, 0)? {
                2 | 3 => return Err(Error::Elf),
                1 => {}
                _ => continue,
            }
            let seg = Self::segment(bytes, h)?;
            let high = seg.base.checked_add(seg.len).ok_or(Error::Bounds)?;
            if seg.base < end || high > limit {
                return Err(Error::Bounds);
            }
            end = high;
            let address = seg.base + seg.prefix as u64;
            found |= seg.executable && entry >= address && entry - address < seg.data.len() as u64;
        }
        if !found {
            return Err(Error::Elf);
        }
        Ok(Self {
            entry,
            headers,
            bytes,
        })
    }
    pub fn entry(&self) -> u64 {
        self.entry
    }
    pub fn segments(&self) -> impl Iterator<Item = Segment<'a>> + '_ {
        self.headers
            .as_chunks::<56>()
            .0
            .iter()
            .filter(|h| h[..4] == 1u32.to_le_bytes())
            .map(|h| Self::segment(self.bytes, h).expect("validated immutable ELF"))
    }
    fn segment(bytes: &'a [u8], h: &[u8]) -> Result<Segment<'a>, Error> {
        let flags = u32_at(h, 4)?;
        let offset = u64_at(h, 8)?;
        let addr = u64_at(h, 16)?;
        let file = u64_at(h, 32)?;
        let mem = u64_at(h, 40)?;
        let align = u64_at(h, 48)?;
        let mask = PAGE as u64 - 1;
        if !matches!(flags, 4..=6)
            || mem == 0
            || file > mem
            || (addr ^ offset) & mask != 0
            || align > 1 && (!align.is_power_of_two() || (addr ^ offset) & (align - 1) != 0)
        {
            return Err(Error::Elf);
        }
        let base = addr & !mask;
        let prefix = addr - base;
        let len = mem.checked_add(prefix + mask).ok_or(Error::Bounds)? & !mask;
        let data = bytes
            .get(size(offset)?..size(offset.checked_add(file).ok_or(Error::Bounds)?)?)
            .ok_or(Error::Bounds)?;
        Ok(Segment {
            base,
            len,
            prefix: prefix as usize,
            data,
            writable: flags & 2 != 0,
            executable: flags & 1 != 0,
        })
    }
}
#[test]
fn static_only_bss_and_bounds() {
    let mut b = [0u8; 256];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (i, v) in [
        (16, 2),
        (18, 183),
        (20, 1),
        (32, 64),
        (52, 64),
        (54, 56),
        (56, 1),
        (64, 1),
        (68, 5),
    ] {
        b[i] = v;
    }
    for (i, v) in [
        (24, 0x40c0u64),
        (80, 0x4000),
        (96, 256),
        (104, 5000),
        (112, 4096),
    ] {
        b[i..i + 8].copy_from_slice(&v.to_le_bytes());
    }
    let elf = Elf::parse(&b, 183, 0x6000).unwrap();
    let seg = elf.segments().next().unwrap();
    assert_eq!((seg.len, seg.data.len()), (8192, 256));
    for n in 0..256 {
        assert!(Elf::parse(&b[..n], 183, 0x6000).is_err());
    }
    for (i, v) in [
        (64, 3),
        (64, 2),
        (68, 7),
        (18, 62),
        (24, 0xff),
        (32, u64::MAX),
        (104, u64::MAX),
        (104, 32),
        (72, 1),
        (112, 3),
    ] {
        let mut bad = b;
        bad[i..i + 8].copy_from_slice(&v.to_le_bytes());
        assert!(Elf::parse(&bad, 183, 0x6000).is_err());
    }
}
