//! Decodes messages with limits, because another process may send any bytes.
//!
//! The types in a message decide how it's decoded, and most of them trust the numbers in it. So
//! this wraps the decoder and everything it hands out, and counts along. There is no change to
//! the format, and plain values such as numbers, texts and byte buffers go straight through.

use std::cell::Cell;
use std::fmt;
use std::mem::size_of;

use serde_core::de::{
    DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde_core::Deserialize;

/// How many values may be inside each other. Decoding, comparing and dropping a value needs stack
/// space for each of them, and running out of that ends the whole process. A list in a list counts
/// as one, or as two if there is an enum in between. The messages of a browser stay far below it.
const MAX_DEPTH: usize = 256;

/// How much memory the parts of lists and maps may take: this, and this many times the size of the
/// message. A part can be much smaller in a message than in memory, such as an empty `Option`.
const MAX_MEMORY: usize = 256 * 1024 * 1024;
const MAX_MEMORY_PER_BYTE: usize = 4;

/// Parts up to this size aren't counted, so that lists of numbers stay fast.
const SMALL: usize = 16;

pub(crate) fn from_bytes<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> postcard::Result<T> {
    let limits = Limits {
        depth: Cell::new(MAX_DEPTH),
        memory: Cell::new(
            MAX_MEMORY.saturating_add(bytes.len().saturating_mul(MAX_MEMORY_PER_BYTE)),
        ),
        length: bytes.len(),
    };
    T::deserialize(limits.on(&mut postcard::Deserializer::from_bytes(bytes)))
}

struct Limits {
    /// How much deeper the values may go.
    depth: Cell<usize>,
    /// How much memory is left.
    memory: Cell<usize>,
    /// The size of the message.
    length: usize,
}

impl Limits {
    #[inline]
    fn on<T>(&self, inner: T) -> Limited<'_, T> {
        Limited {
            inner,
            limits: self,
        }
    }

    /// Runs `decode` one level deeper.
    #[inline]
    fn deeper<T, E: Error>(&self, decode: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let depth = self.depth.get();
        if depth == 0 {
            return Err(E::custom("too many values inside each other"));
        }
        self.depth.set(depth - 1);
        let result = decode();
        self.depth.set(depth);
        result
    }

    #[inline]
    fn use_memory<T, E: Error>(&self) -> Result<(), E> {
        if size_of::<T>() > SMALL {
            let Some(left) = self.memory.get().checked_sub(size_of::<T>()) else {
                return Err(E::custom("the message takes too much memory"));
            };
            self.memory.set(left);
        }
        Ok(())
    }
}

/// A part of the decoder, or of what it decodes for, that keeps to the limits.
struct Limited<'a, T> {
    inner: T,
    limits: &'a Limits,
}

/// Passes on the methods for values that hold no others.
macro_rules! plain {
    ($($method:ident)*) => {
        $(
            #[inline]
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
                self.inner.$method(visitor)
            }
        )*
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Limited<'_, D> {
    type Error = D::Error;

    plain! {
        deserialize_any deserialize_bool deserialize_i8 deserialize_i16 deserialize_i32
        deserialize_i64 deserialize_i128 deserialize_u8 deserialize_u16 deserialize_u32
        deserialize_u64 deserialize_u128 deserialize_f32 deserialize_f64 deserialize_char
        deserialize_str deserialize_string deserialize_bytes deserialize_byte_buf
        deserialize_unit deserialize_identifier deserialize_ignored_any
    }

    #[inline]
    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.inner.deserialize_unit_struct(name, visitor)
    }

    #[inline]
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_option(visitor))
    }

    #[inline]
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_newtype_struct(name, visitor))
    }

    #[inline]
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = WithLength(limits.on(visitor));
        limits.deeper(|| inner.deserialize_seq(visitor))
    }

    #[inline]
    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_tuple(length, visitor))
    }

    #[inline]
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_tuple_struct(name, length, visitor))
    }

    #[inline]
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = WithLength(limits.on(visitor));
        limits.deeper(|| inner.deserialize_map(visitor))
    }

    #[inline]
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_struct(name, fields, visitor))
    }

    #[inline]
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        let Self { inner, limits } = self;
        let visitor = limits.on(visitor);
        limits.deeper(|| inner.deserialize_enum(name, variants, visitor))
    }

    #[inline]
    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

/// Only the methods that a decoder calls for values with others inside.
impl<'de, V: Visitor<'de>> Visitor<'de> for Limited<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    #[inline]
    fn visit_none<E: Error>(self) -> Result<V::Value, E> {
        self.inner.visit_none()
    }

    #[inline]
    fn visit_some<D: Deserializer<'de>>(self, inner: D) -> Result<V::Value, D::Error> {
        self.inner.visit_some(self.limits.on(inner))
    }

    #[inline]
    fn visit_newtype_struct<D: Deserializer<'de>>(self, inner: D) -> Result<V::Value, D::Error> {
        self.inner.visit_newtype_struct(self.limits.on(inner))
    }

    #[inline]
    fn visit_seq<A: SeqAccess<'de>>(self, inner: A) -> Result<V::Value, A::Error> {
        self.inner.visit_seq(self.limits.on(inner))
    }

    #[inline]
    fn visit_map<A: MapAccess<'de>>(self, inner: A) -> Result<V::Value, A::Error> {
        self.inner.visit_map(self.limits.on(inner))
    }

    #[inline]
    fn visit_enum<A: EnumAccess<'de>>(self, inner: A) -> Result<V::Value, A::Error> {
        self.inner.visit_enum(self.limits.on(inner))
    }
}

/// For lists and maps whose length is a number in the message. Each part takes a byte or more, so
/// a length above that of the message is wrong. Without this check, a list of parts that take
/// no bytes would keep the decoder busy forever.
struct WithLength<T>(T);

impl<'de, V: Visitor<'de>> Visitor<'de> for WithLength<Limited<'_, V>> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        self.0.expecting(formatter)
    }

    #[inline]
    fn visit_seq<A: SeqAccess<'de>>(self, parts: A) -> Result<V::Value, A::Error> {
        check_length(parts.size_hint(), self.0.limits)?;
        self.0.visit_seq(parts)
    }

    #[inline]
    fn visit_map<A: MapAccess<'de>>(self, parts: A) -> Result<V::Value, A::Error> {
        check_length(parts.size_hint(), self.0.limits)?;
        self.0.visit_map(parts)
    }
}

#[inline]
fn check_length<E: Error>(length: Option<usize>, limits: &Limits) -> Result<(), E> {
    match length {
        Some(length) if length <= limits.length => Ok(()),
        // The decoder says `None` for lists that are longer than the rest of the message.
        _ => Err(E::custom("a length is larger than the message")),
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Limited<'_, S> {
    type Value = S::Value;

    #[inline]
    fn deserialize<D: Deserializer<'de>>(self, inner: D) -> Result<S::Value, D::Error> {
        self.inner.deserialize(self.limits.on(inner))
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Limited<'_, A> {
    type Error = A::Error;

    #[inline]
    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        self.limits.use_memory::<S::Value, _>()?;
        self.inner.next_element_seed(self.limits.on(seed))
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Limited<'_, A> {
    type Error = A::Error;

    #[inline]
    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        self.limits.use_memory::<S::Value, _>()?;
        self.inner.next_key_seed(self.limits.on(seed))
    }

    #[inline]
    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, A::Error> {
        self.limits.use_memory::<S::Value, _>()?;
        self.inner.next_value_seed(self.limits.on(seed))
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'a, 'de, A: EnumAccess<'de>> EnumAccess<'de> for Limited<'a, A> {
    type Error = A::Error;
    type Variant = Limited<'a, A::Variant>;

    #[inline]
    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), A::Error> {
        let (value, inner) = self.inner.variant_seed(seed)?;
        Ok((value, self.limits.on(inner)))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Limited<'_, A> {
    type Error = A::Error;

    #[inline]
    fn unit_variant(self) -> Result<(), A::Error> {
        self.inner.unit_variant()
    }

    #[inline]
    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, A::Error> {
        self.inner.newtype_variant_seed(self.limits.on(seed))
    }

    #[inline]
    fn tuple_variant<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.inner.tuple_variant(length, self.limits.on(visitor))
    }

    #[inline]
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.inner.struct_variant(fields, self.limits.on(visitor))
    }
}
