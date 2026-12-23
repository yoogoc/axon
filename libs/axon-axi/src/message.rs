//! Typed AXI bodies. Fixed slots are reserved before any nested tails, in
//! declaration order. Only the IPC transport may turn indices into handles.
use crate::dynamic::{Error, MAX_BYTES, MAX_VALUES};
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::ops::Range;

pub type WireResult<T> = Result<T, Error>;

pub trait Message: Sized {
    /// Unpadded width inside a record. Only complete regions are aligned.
    const WIDTH: usize;
    const HAS_HANDLES: bool = false;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()>;
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self>;

    fn encode(&self) -> WireResult<Vec<u8>> {
        Encoder::encode(self, Handles::Unchecked)
    }

    /// Encode a body whose active handle indices must use every attachment
    /// in `0..count` exactly once, in any order. At most 64 are allowed.
    fn encode_with_handles(&self, count: usize) -> WireResult<Vec<u8>> {
        Encoder::encode(self, Handles::checked(count)?)
    }

    fn decode(bytes: &[u8]) -> WireResult<Self> {
        Decoder::decode(bytes, Handles::Unchecked)
    }

    /// Decode a body with the same index checks as [`Message::encode_with_handles`].
    fn decode_with_handles(bytes: &[u8], count: usize) -> WireResult<Self> {
        Decoder::decode(bytes, Handles::checked(count)?)
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Bytes(pub Vec<u8>);

/// Not a capability. The index is relative to this message's attachment table.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct HandleIndex(pub u32);

pub(crate) enum Handles {
    Unchecked,
    // Each set bit is an attachment not yet referenced by the body.
    Remaining(u64),
}

impl Handles {
    pub(crate) fn checked(count: usize) -> WireResult<Self> {
        match count {
            0..64 => Ok(Self::Remaining((1u64 << count) - 1)),
            64 => Ok(Self::Remaining(u64::MAX)),
            _ => Err(Error::LimitExceeded),
        }
    }

    pub(crate) fn take(&mut self, index: u32) -> WireResult<()> {
        if let Self::Remaining(mask) = self {
            let bit = 1u64.checked_shl(index).ok_or(Error::InvalidWire)?;
            if *mask & bit == 0 {
                return Err(Error::InvalidWire);
            }
            *mask &= !bit;
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> WireResult<()> {
        match self {
            Self::Unchecked | Self::Remaining(0) => Ok(()),
            Self::Remaining(_) => Err(Error::InvalidWire),
        }
    }
}

pub struct Encoder {
    bytes: Vec<u8>,
    left: usize,
    handles: Handles,
}
impl Encoder {
    fn encode<T: Message>(value: &T, handles: Handles) -> WireResult<Vec<u8>> {
        let mut encoder = Self {
            bytes: Vec::new(),
            left: MAX_VALUES,
            handles,
        };
        encoder.region(T::WIDTH)?;
        value.write(&mut encoder, 0)?;
        encoder.handles.finish()?;
        Ok(encoder.bytes)
    }
    fn count(&mut self, count: usize) -> WireResult<()> {
        self.left = self.left.checked_sub(count).ok_or(Error::LimitExceeded)?;
        Ok(())
    }
    fn region(&mut self, len: usize) -> WireResult<usize> {
        let start = self.bytes.len();
        if len > MAX_BYTES - start {
            return Err(Error::LimitExceeded);
        }
        self.bytes.resize(start + len.next_multiple_of(8), 0);
        Ok(start)
    }
    fn put(&mut self, at: usize, bytes: &[u8]) -> WireResult<()> {
        self.bytes
            .get_mut(at..)
            .and_then(|s| s.get_mut(..bytes.len()))
            .ok_or(Error::InvalidWire)?
            .copy_from_slice(bytes);
        Ok(())
    }
    fn tail(&mut self, at: usize, len: usize) -> WireResult<usize> {
        let start = self.region(len)?;
        self.put(at, &((start as u64) | ((len as u64) << 32)).to_le_bytes())?;
        Ok(start)
    }
    pub fn tag(&mut self, at: usize, tag: u32) -> WireResult<()> {
        self.put(at, &tag.to_le_bytes())
    }
}

pub struct Decoder<'a> {
    bytes: &'a [u8],
    next: usize,
    // Bound collection allocations even for zero-width or nested elements.
    left: usize,
    handles: Handles,
}
impl<'a> Decoder<'a> {
    fn decode<T: Message>(bytes: &'a [u8], handles: Handles) -> WireResult<T> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::LimitExceeded);
        }
        let mut decoder = Self {
            bytes,
            next: 0,
            left: MAX_VALUES,
            handles,
        };
        decoder.region(T::WIDTH)?;
        let value = T::read(&mut decoder, 0)?;
        if decoder.next != bytes.len() {
            return Err(Error::InvalidWire);
        }
        decoder.handles.finish()?;
        Ok(value)
    }
    fn region(&mut self, len: usize) -> WireResult<Range<usize>> {
        let start = self.next;
        if len > self.bytes.len() - start {
            return Err(Error::InvalidWire);
        }
        let end = start + len;
        let next = start + len.next_multiple_of(8);
        self.zero(end, next - end)?;
        self.next = next;
        Ok(start..end)
    }
    fn get(&self, at: usize, len: usize) -> WireResult<&'a [u8]> {
        self.bytes
            .get(at..)
            .and_then(|s| s.get(..len))
            .ok_or(Error::InvalidWire)
    }
    pub fn zero(&self, at: usize, len: usize) -> WireResult<()> {
        if self.get(at, len)?.iter().any(|b| *b != 0) {
            return Err(Error::InvalidWire);
        }
        Ok(())
    }
    pub fn tag(&self, at: usize) -> WireResult<u32> {
        Ok(u32::from_le_bytes(self.get(at, 4)?.try_into().unwrap()))
    }
    fn tail(&mut self, at: usize) -> WireResult<Range<usize>> {
        if self.tag(at)? as usize != self.next {
            return Err(Error::InvalidWire);
        }
        self.region(self.tag(at + 4)? as usize)
    }
    fn count(&mut self, count: usize) -> WireResult<()> {
        self.left = self.left.checked_sub(count).ok_or(Error::LimitExceeded)?;
        Ok(())
    }
}

macro_rules! number {
    ($($ty:ty),*) => {$(
        impl Message for $ty {
            const WIDTH: usize = 8;
            fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
                encoder.put(at, &self.to_le_bytes())
            }
            fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
                let n = size_of::<Self>();
                let slot = decoder.get(at, 8)?;
                if slot[n..].iter().any(|b| *b != 0) { return Err(Error::InvalidWire); }
                Ok(Self::from_le_bytes(slot[..n].try_into().unwrap()))
            }
        }
    )*};
}
number!(u8, u16, u32, u64, i8, i16, i32, i64);

macro_rules! float {
    ($ty:ty, $bits:ty) => {
        impl Message for $ty {
            const WIDTH: usize = 8;
            fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
                if !self.is_finite() {
                    return Err(Error::NumberOutOfRange);
                }
                self.to_bits().write(encoder, at)
            }
            fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
                let x = Self::from_bits(<$bits>::read(decoder, at)?);
                x.is_finite().then_some(x).ok_or(Error::InvalidWire)
            }
        }
    };
}
float!(f32, u32);
float!(f64, u64);

impl Message for bool {
    const WIDTH: usize = 8;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        u8::from(*self).write(encoder, at)
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        match u8::read(decoder, at)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::InvalidWire),
        }
    }
}
impl Message for () {
    const WIDTH: usize = 0;
    fn write(&self, _: &mut Encoder, _: usize) -> WireResult<()> {
        Ok(())
    }
    fn read(_: &mut Decoder<'_>, _: usize) -> WireResult<Self> {
        Ok(())
    }
}
impl Message for HandleIndex {
    const WIDTH: usize = 8;
    const HAS_HANDLES: bool = true;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        encoder.handles.take(self.0)?;
        self.0.write(encoder, at)
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        let index = u32::read(decoder, at)?;
        decoder.handles.take(index)?;
        Ok(Self(index))
    }
}
impl Message for Bytes {
    const WIDTH: usize = 8;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        let start = encoder.tail(at, self.0.len())?;
        encoder.put(start, &self.0)
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        let range = decoder.tail(at)?;
        Ok(Self(decoder.bytes[range].to_vec()))
    }
}
impl Message for String {
    const WIDTH: usize = 8;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        let start = encoder.tail(at, self.len())?;
        encoder.put(start, self.as_bytes())
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        String::from_utf8(Bytes::read(decoder, at)?.0).map_err(|_| Error::InvalidWire)
    }
}

impl<T: Message> Message for Option<T> {
    const WIDTH: usize = 4 + T::WIDTH;
    const HAS_HANDLES: bool = T::HAS_HANDLES;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        if let Some(value) = self {
            encoder.tag(at, 1)?;
            value.write(encoder, at + 4)?;
        }
        Ok(())
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        match decoder.tag(at)? {
            0 => {
                decoder.zero(at + 4, T::WIDTH)?;
                Ok(None)
            }
            1 => Ok(Some(T::read(decoder, at + 4)?)),
            _ => Err(Error::InvalidWire),
        }
    }
}

impl<T: Message, E: Message> Message for Result<T, E> {
    const WIDTH: usize = 4 + if T::WIDTH > E::WIDTH {
        T::WIDTH
    } else {
        E::WIDTH
    };
    const HAS_HANDLES: bool = T::HAS_HANDLES || E::HAS_HANDLES;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        match self {
            Ok(val) => val.write(encoder, at + 4),
            Err(err) => {
                encoder.tag(at, 1)?;
                err.write(encoder, at + 4)
            }
        }
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        let (value, width) = match decoder.tag(at)? {
            0 => (Ok(T::read(decoder, at + 4)?), 4 + T::WIDTH),
            1 => (Err(E::read(decoder, at + 4)?), 4 + E::WIDTH),
            _ => return Err(Error::InvalidWire),
        };
        decoder.zero(at + width, Self::WIDTH - width)?;
        Ok(value)
    }
}

fn write_items<T: Message>(items: &[T], encoder: &mut Encoder, at: usize) -> WireResult<()> {
    encoder.count(items.len())?;
    for (i, item) in items.iter().enumerate() {
        item.write(encoder, at + i * T::WIDTH)?;
    }
    Ok(())
}
fn read_items<T: Message>(
    decoder: &mut Decoder<'_>,
    at: usize,
    count: usize,
) -> WireResult<Vec<T>> {
    decoder.count(count)?;
    (0..count)
        .map(|i| T::read(decoder, at + i * T::WIDTH))
        .collect()
}
impl<T: Message, const N: usize> Message for [T; N] {
    const WIDTH: usize = T::WIDTH * N;
    const HAS_HANDLES: bool = T::HAS_HANDLES;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        write_items(self, encoder, at)
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        read_items(decoder, at, N)?
            .try_into()
            .map_err(|_| Error::InvalidWire)
    }
}
impl<T: Message> Message for Vec<T> {
    const WIDTH: usize = 8;
    const HAS_HANDLES: bool = T::HAS_HANDLES;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        if T::WIDTH == 0 {
            return Err(Error::InvalidSchema);
        }
        let len = self
            .len()
            .checked_mul(T::WIDTH)
            .ok_or(Error::LimitExceeded)?;
        let start = encoder.tail(at, len)?;
        write_items(self, encoder, start)
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        if T::WIDTH == 0 {
            return Err(Error::InvalidSchema);
        }
        let slots = decoder.tail(at)?;
        if !slots.len().is_multiple_of(T::WIDTH) {
            return Err(Error::InvalidWire);
        }
        read_items(decoder, slots.start, slots.len() / T::WIDTH)
    }
}
impl<T: Message> Message for BTreeMap<String, T> {
    const WIDTH: usize = 8;
    const HAS_HANDLES: bool = T::HAS_HANDLES;
    fn write(&self, encoder: &mut Encoder, at: usize) -> WireResult<()> {
        let width = 8 + T::WIDTH;
        let len = self.len().checked_mul(width).ok_or(Error::LimitExceeded)?;
        encoder.count(self.len())?;
        let mut pos = encoder.tail(at, len)?;
        for (key, value) in self {
            key.write(encoder, pos)?;
            value.write(encoder, pos + 8)?;
            pos += width;
        }
        Ok(())
    }
    fn read(decoder: &mut Decoder<'_>, at: usize) -> WireResult<Self> {
        let slots = decoder.tail(at)?;
        let width = 8 + T::WIDTH;
        if !slots.len().is_multiple_of(width) {
            return Err(Error::InvalidWire);
        }
        decoder.count(slots.len() / width)?;
        let mut values = Self::new();
        for pos in slots.step_by(width) {
            let key = String::read(decoder, pos)?;
            let value = T::read(decoder, pos + 8)?;
            if values.insert(key, value).is_some() {
                return Err(Error::InvalidWire);
            }
        }
        Ok(values)
    }
}
