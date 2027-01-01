//! 失真兼容事件反序列化的所有权移交型轻量 DOM（仅在慢路径：含枚举事件或乱序键时启用）。

use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

pub(super) const MAX_RAW_DEPTH: u8 = 64;

#[derive(Debug)]
pub(super) enum RawValue {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    F64(f64),
    String(String),
    Seq(Vec<RawValue>),
    Map(Vec<(String, RawValue)>),
}

pub(super) struct RawSeed(pub(super) u8);

impl<'de> DeserializeSeed<'de> for RawSeed {
    type Value = RawValue;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.0 == 0 {
            return Err(de::Error::custom("事件载荷 JSON 嵌套层级超过上限"));
        }
        deserializer.deserialize_any(RawVisitor(self.0))
    }
}

struct RawVisitor(u8);

impl<'de> Visitor<'de> for RawVisitor {
    type Value = RawValue;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("任意合法 JSON 值")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(RawValue::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(RawValue::I64(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(RawValue::U64(v))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok(RawValue::F64(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(RawValue::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(RawValue::String(v))
    }
    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(RawValue::Null)
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(RawValue::Null)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        RawSeed(self.0.saturating_sub(1)).deserialize(d)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let next_depth = self.0.saturating_sub(1);
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(RawSeed(next_depth))? {
            items.push(elem);
        }
        Ok(RawValue::Seq(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let next_depth = self.0.saturating_sub(1);
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let val = map.next_value_seed(RawSeed(next_depth))?;
            entries.push((key, val));
        }
        Ok(RawValue::Map(entries))
    }
}

#[derive(Debug)]
pub(super) struct ReplayError(pub(super) String);

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReplayError {}

impl de::Error for ReplayError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// 按值消费 `RawValue`：通过 `visit_string` 与 `StringDeserializer` 零拷贝移交堆内存，避免二次克隆。
pub(super) struct OwnedRawDeserializer(pub(super) RawValue);

impl<'de> Deserializer<'de> for OwnedRawDeserializer {
    type Error = ReplayError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::Null => visitor.visit_unit(),
            RawValue::Bool(b) => visitor.visit_bool(b),
            RawValue::U64(n) => visitor.visit_u64(n),
            RawValue::I64(n) => visitor.visit_i64(n),
            RawValue::F64(n) => visitor.visit_f64(n),
            RawValue::String(s) => visitor.visit_string(s),
            RawValue::Seq(items) => visitor.visit_seq(OwnedSeqAccess(items.into_iter())),
            RawValue::Map(entries) => visitor.visit_map(OwnedMapAccess {
                iter: entries.into_iter(),
                value: None,
            }),
        }
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            RawValue::String(s) => visitor.visit_enum(de::value::StringDeserializer::new(s)),
            RawValue::Map(entries) => visitor.visit_enum(OwnedMapAccess {
                iter: entries.into_iter(),
                value: None,
            }),
            _ => self.deserialize_any(visitor),
        }
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

struct OwnedSeqAccess(std::vec::IntoIter<RawValue>);

impl<'de> SeqAccess<'de> for OwnedSeqAccess {
    type Error = ReplayError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.0.next() {
            Some(item) => seed.deserialize(OwnedRawDeserializer(item)).map(Some),
            None => Ok(None),
        }
    }
}

struct OwnedMapAccess {
    iter: std::vec::IntoIter<(String, RawValue)>,
    value: Option<RawValue>,
}

impl<'de> MapAccess<'de> for OwnedMapAccess {
    type Error = ReplayError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, val)) => {
                self.value = Some(val);
                seed.deserialize(de::value::StringDeserializer::new(key))
                    .map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let Some(val) = self.value.take() else {
            return Err(de::Error::custom("内部映射状态缺失"));
        };
        seed.deserialize(OwnedRawDeserializer(val))
    }
}

impl<'de> de::EnumAccess<'de> for OwnedMapAccess {
    type Error = ReplayError;
    type Variant = Self;

    fn variant_seed<V>(mut self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let Some((key, val)) = self.iter.next() else {
            return Err(de::Error::custom("枚举映射为空"));
        };
        self.value = Some(val);
        let variant = seed.deserialize(de::value::StringDeserializer::new(key))?;
        Ok((variant, self))
    }
}

impl<'de> de::VariantAccess<'de> for OwnedMapAccess {
    type Error = ReplayError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(mut self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let Some(val) = self.value.take() else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        seed.deserialize(OwnedRawDeserializer(val))
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Some(val) = self.value else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        OwnedRawDeserializer(val).deserialize_seq(visitor)
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Some(val) = self.value else {
            return Err(de::Error::custom("枚举载荷缺失"));
        };
        OwnedRawDeserializer(val).deserialize_map(visitor)
    }
}
