use std::borrow::Cow;

use serde::{
    de::{self, Deserializer, Error as DeError, Visitor},
    forward_to_deserialize_any,
};

use crate::{
    path::{Path, PathIter},
    quoter::bytes_to_string_lossy,
    Quoter, ResourcePath,
};

thread_local! {
    static FULL_QUOTER: Quoter = Quoter::new(b"", b"");
}

/// Percent-decodes a path value, or returns `None` if it has nothing to decode.
fn decode_bytes(value: &str) -> Option<Vec<u8>> {
    // values without '%' are returned unchanged, so skip the thread-local quoter
    if !value.contains('%') {
        return None;
    }

    FULL_QUOTER.with(|q| q.requote(value.as_bytes()))
}

fn decode_value(value: &str) -> Option<String> {
    decode_bytes(value).map(bytes_to_string_lossy)
}

macro_rules! unsupported_type {
    ($trait_fn:ident, $name:expr) => {
        fn $trait_fn<V>(self, _: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            Err(de::Error::custom(concat!("unsupported type: ", $name)))
        }
    };
}

macro_rules! parse_single_value {
    ($trait_fn:ident) => {
        parse_single_value!($trait_fn, $trait_fn);
    };
    ($trait_fn:ident, $visit_fn:ident) => {
        fn $trait_fn<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            if self.path.segment_count() != 1 {
                Err(de::value::Error::custom(
                    format!(
                        "wrong number of parameters: {} expected 1",
                        self.path.segment_count()
                    )
                    .as_str(),
                ))
            } else {
                Value::new(&self.path[0]).$visit_fn(visitor)
            }
        }
    };
}

macro_rules! parse_value {
    ($trait_fn:ident, $visit_fn:ident, $tp:tt) => {
        fn $trait_fn<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            let decoded = decode_value(self.value)
                .map(Cow::Owned)
                .unwrap_or(Cow::Borrowed(self.value));

            let v = decoded.parse().map_err(|_| {
                de::value::Error::custom(format!("can not parse {:?} to a {}", self.value, $tp))
            })?;

            visitor.$visit_fn(v)
        }
    };
}

pub struct PathDeserializer<'de, T: ResourcePath> {
    path: &'de Path<T>,
}

impl<'de, T: ResourcePath + 'de> PathDeserializer<'de, T> {
    pub fn new(path: &'de Path<T>) -> Self {
        PathDeserializer { path }
    }
}

impl<'de, T: ResourcePath + 'de> Deserializer<'de> for PathDeserializer<'de, T> {
    type Error = de::value::Error;

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Serde buffers flattened fields with deserialize_any before it knows their types.
        // Keep the decoded text so that numeric IDs retain signs and leading zeros.
        visitor.visit_map(ParamsDeserializer {
            params: self.path.iter(),
            current: None,
            infer_numbers: false,
        })
    }

    fn deserialize_struct<V>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(ParamsDeserializer {
            params: self.path.iter(),
            current: None,
            infer_numbers: true,
        })
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.path.segment_count() < len {
            Err(de::value::Error::custom(
                format!(
                    "wrong number of parameters: {} expected {}",
                    self.path.segment_count(),
                    len
                )
                .as_str(),
            ))
        } else {
            visitor.visit_seq(ParamsSeq {
                params: self.path.iter(),
            })
        }
    }

    fn deserialize_tuple_struct<V>(
        self,
        _: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.path.segment_count() < len {
            Err(de::value::Error::custom(
                format!(
                    "wrong number of parameters: {} expected {}",
                    self.path.segment_count(),
                    len
                )
                .as_str(),
            ))
        } else {
            visitor.visit_seq(ParamsSeq {
                params: self.path.iter(),
            })
        }
    }

    fn deserialize_enum<V>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.path.is_empty() {
            Err(de::value::Error::custom("expected at least one parameters"))
        } else {
            visitor.visit_enum(ValueEnum {
                value: &self.path[0],
            })
        }
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_seq(ParamsSeq {
            params: self.path.iter(),
        })
    }

    unsupported_type!(deserialize_option, "Option<T>");
    unsupported_type!(deserialize_identifier, "identifier");
    unsupported_type!(deserialize_ignored_any, "ignored_any");

    parse_single_value!(deserialize_any);
    parse_single_value!(deserialize_bool);
    parse_single_value!(deserialize_i8);
    parse_single_value!(deserialize_i16);
    parse_single_value!(deserialize_i32);
    parse_single_value!(deserialize_i64);
    parse_single_value!(deserialize_u8);
    parse_single_value!(deserialize_u16);
    parse_single_value!(deserialize_u32);
    parse_single_value!(deserialize_u64);
    parse_single_value!(deserialize_f32);
    parse_single_value!(deserialize_f64);
    parse_single_value!(deserialize_str);
    parse_single_value!(deserialize_string);
    parse_single_value!(deserialize_bytes);
    parse_single_value!(deserialize_byte_buf);
    parse_single_value!(deserialize_char);
}

struct ParamsDeserializer<'de, T: ResourcePath> {
    params: PathIter<'de, T>,
    current: Option<(&'de str, &'de str)>,
    infer_numbers: bool,
}

impl<'de, T: ResourcePath> de::MapAccess<'de> for ParamsDeserializer<'de, T> {
    type Error = de::value::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: de::DeserializeSeed<'de>,
    {
        self.current = self.params.next().map(|ref item| (item.0, item.1));
        match self.current {
            Some((key, _)) => Ok(Some(seed.deserialize(Key { key })?)),
            None => Ok(None),
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: de::DeserializeSeed<'de>,
    {
        if let Some((_, value)) = self.current.take() {
            seed.deserialize(Value {
                value,
                infer_numbers: self.infer_numbers,
            })
        } else {
            Err(de::value::Error::custom("unexpected item"))
        }
    }
}

struct Key<'de> {
    key: &'de str,
}

impl<'de> Deserializer<'de> for Key<'_> {
    type Error = de::value::Error;

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.key)
    }

    fn deserialize_any<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(de::value::Error::custom("Unexpected"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
            byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum ignored_any
    }
}

struct Value<'de> {
    value: &'de str,
    infer_numbers: bool,
}

impl<'de> Value<'de> {
    fn new(value: &'de str) -> Self {
        Self {
            value,
            infer_numbers: true,
        }
    }
}

impl<'de> Deserializer<'de> for Value<'de> {
    type Error = de::value::Error;

    parse_value!(deserialize_bool, visit_bool, "bool");
    parse_value!(deserialize_i8, visit_i8, "i8");
    parse_value!(deserialize_i16, visit_i16, "i16");
    parse_value!(deserialize_i32, visit_i32, "i32");
    parse_value!(deserialize_i64, visit_i64, "i64");
    parse_value!(deserialize_u8, visit_u8, "u8");
    parse_value!(deserialize_u16, visit_u16, "u16");
    parse_value!(deserialize_u32, visit_u32, "u32");
    parse_value!(deserialize_u64, visit_u64, "u64");
    parse_value!(deserialize_f32, visit_f32, "f32");
    parse_value!(deserialize_f64, visit_f64, "f64");
    parse_value!(deserialize_char, visit_char, "char");

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match decode_value(self.value) {
            Some(s) => visitor.visit_string(s),
            None => visitor.visit_borrowed_str(self.value),
        }
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match decode_bytes(self.value) {
            Some(bytes) => visitor.visit_byte_buf(bytes),
            None => visitor.visit_borrowed_bytes(self.value.as_bytes()),
        }
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_enum<V>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_enum(ValueEnum { value: self.value })
    }

    fn deserialize_newtype_struct<V>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value_seq = ValueSeq::new(self.value);
        if len == value_seq.len() {
            visitor.visit_seq(value_seq)
        } else {
            Err(de::value::Error::custom(
                "path and tuple lengths don't match",
            ))
        }
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_seq(ValueSeq::new(self.value))
    }

    fn deserialize_struct<V>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(de::value::Error::custom("unsupported type: struct"))
    }

    fn deserialize_tuple_struct<V>(
        self,
        _: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if !self.infer_numbers {
            return self.deserialize_str(visitor);
        }

        let decoded = decode_value(self.value)
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(self.value));

        let s = decoded.as_ref();
        // We have to do it manually here on behalf of serde.
        if let Ok(v) = s.parse::<u64>() {
            if let Ok(v) = u32::try_from(v) {
                return visitor.visit_u32(v);
            }

            return visitor.visit_u64(v);
        }

        if let Ok(v) = s.parse::<i64>() {
            if let Ok(v) = i32::try_from(v) {
                return visitor.visit_i32(v);
            }

            return visitor.visit_i64(v);
        }

        match decoded {
            Cow::Borrowed(value) => visitor.visit_borrowed_str(value),
            Cow::Owned(value) => visitor.visit_string(value),
        }
    }

    unsupported_type!(deserialize_map, "map");
    unsupported_type!(deserialize_identifier, "identifier");
}

struct ParamsSeq<'de, T: ResourcePath> {
    params: PathIter<'de, T>,
}

impl<'de, T: ResourcePath> de::SeqAccess<'de> for ParamsSeq<'de, T> {
    type Error = de::value::Error;

    fn next_element_seed<U>(&mut self, seed: U) -> Result<Option<U::Value>, Self::Error>
    where
        U: de::DeserializeSeed<'de>,
    {
        match self.params.next() {
            Some(item) => Ok(Some(seed.deserialize(Value::new(item.1))?)),
            None => Ok(None),
        }
    }
}

struct ValueEnum<'de> {
    value: &'de str,
}

impl<'de> de::EnumAccess<'de> for ValueEnum<'de> {
    type Error = de::value::Error;
    type Variant = UnitVariant;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: de::DeserializeSeed<'de>,
    {
        let decoded = decode_value(self.value);
        let key = decoded.as_deref().unwrap_or(self.value);

        Ok((seed.deserialize(Key { key })?, UnitVariant))
    }
}

struct UnitVariant;

impl<'de> de::VariantAccess<'de> for UnitVariant {
    type Error = de::value::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, _seed: T) -> Result<T::Value, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        Err(de::value::Error::custom("not supported"))
    }

    fn tuple_variant<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(de::value::Error::custom("not supported"))
    }

    fn struct_variant<V>(self, _: &'static [&'static str], _: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(de::value::Error::custom("not supported"))
    }
}

struct ValueSeq<'de> {
    elems: std::str::Split<'de, char>,
}

impl<'de> ValueSeq<'de> {
    fn new(value: &'de str) -> Self {
        Self {
            elems: value.split('/'),
        }
    }

    fn len(&self) -> usize {
        self.elems.clone().filter(|s| !s.is_empty()).count()
    }
}

impl<'de> de::SeqAccess<'de> for ValueSeq<'de> {
    type Error = de::value::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        for elem in &mut self.elems {
            if !elem.is_empty() {
                return seed.deserialize(Value::new(elem)).map(Some);
            }
        }

        Ok(None)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.len())
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::{router::Router, ResourceDef};

    #[derive(Deserialize)]
    struct MyStruct {
        key: String,
        value: String,
    }

    #[derive(Debug, Deserialize)]
    struct Test1(String, u32);

    #[derive(Debug, Deserialize)]
    struct Test2 {
        key: String,
        value: u32,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(rename_all = "lowercase")]
    enum TestEnum {
        Val1,
        Val2,
    }

    #[derive(Debug, Deserialize)]
    struct Test3 {
        val: TestEnum,
    }

    #[derive(Debug, Deserialize)]
    struct TestSeq1 {
        tail: Vec<String>,
    }

    #[derive(Debug, Deserialize)]
    struct TestSeq2 {
        tail: (String, String, String),
    }

    #[derive(Debug, Deserialize)]
    struct TestSeq3 {
        tail: TestTupleStruct,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestTupleStruct(String, String, String);

    #[derive(Debug, Deserialize, PartialEq)]
    struct UnitPath;

    #[derive(Debug, Deserialize, PartialEq)]
    struct NewtypePath(String);

    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    enum NonUnitEnum {
        Newtype(String),
        Tuple(String, String),
        Struct { value: String },
    }

    #[test]
    fn test_request_extract() {
        let mut router = Router::<()>::build();
        router.path("/{key}/{value}/", ());
        let router = router.finish();

        let mut path = Path::new("/name/user1/");
        assert!(router.recognize(&mut path).is_some());

        let s: MyStruct = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(s.key, "name");
        assert_eq!(s.value, "user1");

        let s: (String, String) =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(s.0, "name");
        assert_eq!(s.1, "user1");

        let mut router = Router::<()>::build();
        router.path("/{key}/{value}/", ());
        let router = router.finish();

        let mut path = Path::new("/name/32/");
        assert!(router.recognize(&mut path).is_some());

        let s: Test1 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(s.0, "name");
        assert_eq!(s.1, 32);

        let s: Test2 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(s.key, "name");
        assert_eq!(s.value, 32);

        let s: (String, u8) = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(s.0, "name");
        assert_eq!(s.1, 32);

        let res: Vec<String> = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(res[0], "name".to_owned());
        assert_eq!(res[1], "32".to_owned());
    }

    #[test]
    fn flattened_string_preserves_numeric_segments() {
        #[derive(Deserialize)]
        struct Common {
            id: String,
        }

        #[derive(Deserialize)]
        struct Params {
            #[serde(flatten)]
            common: Common,
        }

        let rdef = ResourceDef::new("/{id}");

        for (input, expected) in [
            ("/abc", "abc"),
            ("/123", "123"),
            ("/007", "007"),
            ("/+5", "+5"),
            ("/%30%307", "007"),
        ] {
            let mut path = Path::new(input);
            assert!(rdef.capture_match_info(&mut path));

            let params = Params::deserialize(PathDeserializer::new(&path)).unwrap();
            assert_eq!(params.common.id, expected);
        }
    }

    #[test]
    fn typed_number_alongside_flattened_strings() {
        #[derive(Deserialize)]
        struct Params {
            count: u32,
            #[serde(flatten)]
            fields: MyStruct,
        }

        let rdef = ResourceDef::new("/{key}/{count}/{value}");
        let mut path = Path::new("/007/42/+5");
        assert!(rdef.capture_match_info(&mut path));

        let params = path.load::<Params>().unwrap();
        assert_eq!(params.count, 42);
        assert_eq!(params.fields.key, "007");
        assert_eq!(params.fields.value, "+5");
    }

    #[test]
    fn test_extract_path_single() {
        let mut router = Router::<()>::build();
        router.path("/{value}/", ());
        let router = router.finish();

        let mut path = Path::new("/32/");
        assert!(router.recognize(&mut path).is_some());
        let i: i8 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i, 32);

        let unit: () = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(unit, ());

        let unit_struct: UnitPath =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(unit_struct, UnitPath);

        let newtype: NewtypePath =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(newtype, NewtypePath("32".to_owned()));
    }

    #[test]
    fn test_extract_enum() {
        let mut router = Router::<()>::build();
        router.path("/{val}/", ());
        let router = router.finish();

        let mut path = Path::new("/val1/");
        assert!(router.recognize(&mut path).is_some());
        let i: TestEnum = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i, TestEnum::Val1);

        let mut router = Router::<()>::build();
        router.path("/{val1}/{val2}/", ());
        let router = router.finish();

        let mut path = Path::new("/val1/val2/");
        assert!(router.recognize(&mut path).is_some());
        let i: (TestEnum, TestEnum) =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i, (TestEnum::Val1, TestEnum::Val2));

        let path = Path::new("/static");
        let result: Result<TestEnum, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("expected at least one parameters"));

        let resource = ResourceDef::new("/{variant}");

        let mut path = Path::new("/Newtype");
        assert!(resource.capture_match_info(&mut path));
        let newtype: Result<NonUnitEnum, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(newtype.unwrap_err().to_string().contains("not supported"));

        let mut path = Path::new("/Tuple");
        assert!(resource.capture_match_info(&mut path));
        let tuple: Result<NonUnitEnum, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(tuple.unwrap_err().to_string().contains("not supported"));

        let mut path = Path::new("/Struct");
        assert!(resource.capture_match_info(&mut path));
        let structure: Result<NonUnitEnum, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(structure.unwrap_err().to_string().contains("not supported"));
    }

    #[test]
    fn test_extract_enum_value() {
        let mut router = Router::<()>::build();
        router.path("/{val}/", ());
        let router = router.finish();

        let mut path = Path::new("/val1/");
        assert!(router.recognize(&mut path).is_some());
        let i: Test3 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i.val, TestEnum::Val1);

        let mut path = Path::new("/val3/");
        assert!(router.recognize(&mut path).is_some());
        let i: Result<Test3, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(i.unwrap_err().to_string().contains("unknown variant"));
    }

    #[test]
    fn captured_enum_variants_are_percent_decoded() {
        #[derive(Debug, Deserialize, PartialEq)]
        enum Language {
            #[serde(rename = "c++")]
            Cpp,
            #[serde(rename = "a b")]
            Ab,
        }

        #[derive(Deserialize)]
        struct Params {
            val: Language,
        }

        let resource = ResourceDef::new("/{val}");

        for (raw, decoded, expected) in [
            ("/c++", "c++", Language::Cpp),
            ("/c%2B%2B", "c++", Language::Cpp),
            ("/a%20b", "a b", Language::Ab),
        ] {
            let mut path = Path::new(raw);
            assert!(resource.capture_match_info(&mut path));

            assert_eq!(path.load::<(String,)>().unwrap().0, decoded);
            assert_eq!(path.load::<(Language,)>().unwrap().0, expected);
            assert_eq!(path.load::<Params>().unwrap().val, expected);
            assert_eq!(path.load::<Language>().unwrap(), expected);
        }
    }

    #[test]
    fn test_extract_seq() {
        let mut router = Router::<()>::build();
        router.path("/path/to/{tail}*", ());
        let router = router.finish();

        let mut path = Path::new("/path/to/tail/with/slash%2fes");
        assert!(router.recognize(&mut path).is_some());

        let i: (String,) = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i.0, "tail/with/slash/es".to_owned());

        let i: TestSeq1 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(
            i.tail,
            vec!["tail".to_owned(), "with".to_owned(), "slash/es".to_owned()]
        );

        let i: TestSeq2 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(
            i.tail,
            ("tail".to_owned(), "with".to_owned(), "slash/es".to_owned())
        );

        let i: TestSeq3 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(
            i.tail,
            TestTupleStruct("tail".to_owned(), "with".to_owned(), "slash/es".to_owned())
        );

        let optional: Vec<Option<String>> =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(optional, vec![Some("tail/with/slash/es".to_owned())]);

        let ignored: Vec<de::IgnoredAny> =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(ignored.len(), 1);

        let units: Vec<()> = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(units, vec![()]);

        let unit_structs: Vec<UnitPath> =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(unit_structs, vec![UnitPath]);

        let newtypes: Vec<NewtypePath> =
            de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(newtypes, vec![NewtypePath("tail/with/slash/es".to_owned())]);

        let mut path = Path::new("/path/to/one//two/");
        assert!(router.recognize(&mut path).is_some());
        let i: TestSeq1 = de::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(i.tail, vec!["one".to_owned(), "two".to_owned()]);
    }

    #[test]
    fn captured_bytes_are_percent_decoded() {
        #[derive(Debug, PartialEq)]
        struct Bytes(Vec<u8>);

        impl<'de> Deserialize<'de> for Bytes {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct BytesVisitor;

                impl<'de> Visitor<'de> for BytesVisitor {
                    type Value = Bytes;

                    fn expecting(
                        &self,
                        formatter: &mut std::fmt::Formatter<'_>,
                    ) -> std::fmt::Result {
                        formatter.write_str("bytes")
                    }

                    fn visit_borrowed_bytes<E>(self, value: &'de [u8]) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        Ok(Bytes(value.to_vec()))
                    }

                    fn visit_byte_buf<E>(self, value: Vec<u8>) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        Ok(Bytes(value))
                    }
                }

                deserializer.deserialize_byte_buf(BytesVisitor)
            }
        }

        let resource = ResourceDef::new("/{value}");

        for (input, expected) in [
            ("/bytes", b"bytes".as_slice()),
            ("/%62ytes", b"bytes"),
            ("/%41%42", b"AB"),
            ("/%C3%A9", b"\xC3\xA9"),
            ("/%FF", b"\xFF"),
            ("/%00%FF%FE", b"\x00\xFF\xFE"),
        ] {
            let mut path = Path::new(input);
            assert!(resource.capture_match_info(&mut path));

            let bytes = path.load::<Bytes>().unwrap();
            assert_eq!(bytes.0, expected, "{input}");
        }
    }

    #[test]
    fn captured_tuples_require_matching_lengths() {
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        struct TupleValues {
            tail: (String, String),
        }

        let resource = ResourceDef::new("/path/{tail}*");
        let mut path = Path::new("/path/one/two/three");
        assert!(resource.capture_match_info(&mut path));

        let tuple: Result<TupleValues, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(tuple
            .unwrap_err()
            .to_string()
            .contains("path and tuple lengths don't match"));
    }

    #[test]
    fn captured_values_reject_nested_structs() {
        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        struct Nested {
            value: String,
        }

        #[allow(dead_code)]
        #[derive(Debug, Deserialize)]
        struct StructValues {
            tail: Nested,
        }

        let resource = ResourceDef::new("/path/{tail}*");
        let mut path = Path::new("/path/one/two/three");
        assert!(resource.capture_match_info(&mut path));

        let nested: Result<StructValues, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(nested
            .unwrap_err()
            .to_string()
            .contains("unsupported type: struct"));
    }

    #[test]
    fn test_value_seq_size_hint_counts_remaining_elements() {
        use serde::de::SeqAccess as _;

        let mut seq = ValueSeq::new("tail/with/slash");

        assert_eq!(seq.size_hint(), Some(3));

        let elem = seq.next_element::<String>().unwrap();
        assert_eq!(elem.as_deref(), Some("tail"));
        assert_eq!(seq.size_hint(), Some(2));
    }

    #[test]
    fn test_extract_errors() {
        let mut router = Router::<()>::build();
        router.path("/{value}/", ());
        let router = router.finish();

        let mut path = Path::new("/name/");
        assert!(router.recognize(&mut path).is_some());

        let s: Result<Test1, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(s
            .unwrap_err()
            .to_string()
            .contains("wrong number of parameters"));

        let s: Result<Test2, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(s.unwrap_err().to_string().contains("can not parse"));

        let s: Result<(String, String), de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(s
            .unwrap_err()
            .to_string()
            .contains("wrong number of parameters"));

        let s: Result<u32, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(s.unwrap_err().to_string().contains("can not parse"));

        let option: Result<Option<String>, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(option
            .unwrap_err()
            .to_string()
            .contains("unsupported type: Option<T>"));

        let ignored: Result<de::IgnoredAny, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(ignored
            .unwrap_err()
            .to_string()
            .contains("unsupported type: ignored_any"));

        struct IdentifierVisitor;

        impl<'de> Visitor<'de> for IdentifierVisitor {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an identifier")
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(())
            }
        }

        let identifier = serde::Deserializer::deserialize_identifier(
            PathDeserializer::new(&path),
            IdentifierVisitor,
        );
        assert!(identifier
            .unwrap_err()
            .to_string()
            .contains("unsupported type: identifier"));
    }

    #[test]
    fn deserialize_path_decode_string() {
        let rdef = ResourceDef::new("/{key}");

        let mut path = Path::new("/%25");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: String = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment, "%");

        let mut path = Path::new("/%2F");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: String = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment, "/")
    }

    #[test]
    fn deserialize_path_borrows_values_without_escapes() {
        let rdef = ResourceDef::new("/{key}/{value}");

        let mut path = Path::new("/name/user1");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let (key, value): (&str, &str) = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(key, "name");
        assert_eq!(value, "user1");
    }

    #[test]
    fn deserialize_path_decode_seq() {
        let rdef = ResourceDef::new("/{key}/{value}");

        let mut path = Path::new("/%30%25/%30%2F");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: (String, String) = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment.0, "0%");
        assert_eq!(segment.1, "0/");
    }

    #[test]
    fn deserialize_path_decode_map() {
        use std::collections::HashMap;

        use serde::de::{MapAccess, Visitor};

        struct ValueBeforeKey;

        impl<'de> Visitor<'de> for ValueBeforeKey {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                map.next_value::<String>().map(|_| ())
            }
        }

        #[derive(Deserialize)]
        struct Vals {
            key: String,
            value: String,
        }

        let rdef = ResourceDef::new("/{key}/{value}");

        let mut path = Path::new("/%25/%2F");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let vals: Vals = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(vals.key, "%");
        assert_eq!(vals.value, "/");

        let vals: Result<HashMap<String, String>, de::value::Error> =
            de::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(vals.unwrap_err().to_string().contains("Unexpected"));

        let vals =
            serde::Deserializer::deserialize_map(PathDeserializer::new(&path), ValueBeforeKey);
        assert!(vals.unwrap_err().to_string().contains("unexpected item"));
    }

    #[test]
    fn deserialize_path_decode_any() {
        #[derive(Debug, PartialEq)]
        pub enum AnyEnumCustom {
            String(String),
            Int(u32),
            Other,
        }

        impl<'de> Deserialize<'de> for AnyEnumCustom {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                struct Vis;
                impl<'de> Visitor<'de> for Vis {
                    type Value = AnyEnumCustom;

                    fn expecting<'a>(&self, f: &mut std::fmt::Formatter<'a>) -> std::fmt::Result {
                        write!(f, "my thing")
                    }

                    fn visit_u32<E>(self, v: u32) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        Ok(AnyEnumCustom::Int(v))
                    }

                    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        match u32::try_from(v) {
                            Ok(v) => Ok(AnyEnumCustom::Int(v)),
                            Err(_) => Ok(AnyEnumCustom::String(format!("some str: {v}"))),
                        }
                    }

                    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
                    where
                        E: serde::de::Error,
                    {
                        match u32::try_from(v) {
                            Ok(v) => Ok(AnyEnumCustom::Int(v)),
                            Err(_) => Ok(AnyEnumCustom::String(format!("some str: {v}"))),
                        }
                    }

                    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                        v.parse().map(AnyEnumCustom::Int).or_else(|_| {
                            Ok(match v {
                                "other" => AnyEnumCustom::Other,
                                _ => AnyEnumCustom::String(format!("some str: {v}")),
                            })
                        })
                    }
                }

                deserializer.deserialize_any(Vis)
            }
        }

        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(untagged)]
        pub enum AnyEnumDerive {
            String(String),
            Int(u32),
            Other,
        }

        // single
        let rdef = ResourceDef::new("/{key}");

        let mut path = Path::new("/%25");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: AnyEnumCustom = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment, AnyEnumCustom::String("some str: %".to_string()));

        let mut path = Path::new("/%25");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: AnyEnumDerive = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment, AnyEnumDerive::String("%".to_string()));

        // seq
        let rdef = ResourceDef::new("/{key}/{value}");

        let mut path = Path::new("/other/123");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let segment: (AnyEnumCustom, AnyEnumDerive) = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(segment.0, AnyEnumCustom::Other);
        assert_eq!(segment.1, AnyEnumDerive::Int(123));

        // map
        #[derive(Deserialize)]
        struct Vals {
            key: AnyEnumCustom,
            value: AnyEnumDerive,
        }

        let rdef = ResourceDef::new("/{key}/{value}");

        let mut path = Path::new("/123/%2F");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let vals: Vals = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(vals.key, AnyEnumCustom::Int(123));
        assert_eq!(vals.value, AnyEnumDerive::String("/".to_string()));

        let rdef = ResourceDef::new("/{key}");

        let mut path = Path::new("/4294967296");
        rdef.capture_match_info(&mut path);
        let segment: AnyEnumCustom =
            serde::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(
            segment,
            AnyEnumCustom::String("some str: 4294967296".to_string())
        );

        let mut path = Path::new("/-123");
        rdef.capture_match_info(&mut path);
        let segment: AnyEnumCustom =
            serde::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(segment, AnyEnumCustom::String("some str: -123".to_string()));

        let mut path = Path::new("/-2147483649");
        rdef.capture_match_info(&mut path);
        let segment: AnyEnumCustom =
            serde::Deserialize::deserialize(PathDeserializer::new(&path)).unwrap();
        assert_eq!(
            segment,
            AnyEnumCustom::String("some str: -2147483649".to_string())
        );

        let mut path = Path::new("/one/two");
        let rdef = ResourceDef::new("/{key}/{value}");
        rdef.capture_match_info(&mut path);
        let result: Result<AnyEnumCustom, de::value::Error> =
            serde::Deserialize::deserialize(PathDeserializer::new(&path));
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("wrong number of parameters"));
    }

    #[test]
    fn deserialize_borrowed() {
        #[derive(Debug, Deserialize)]
        struct Params<'a> {
            val: &'a str,
        }

        let rdef = ResourceDef::new("/{val}");

        let mut path = Path::new("/X");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        let params: Params<'_> = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(params.val, "X");
        let de = PathDeserializer::new(&path);
        let params: &str = serde::Deserialize::deserialize(de).unwrap();
        assert_eq!(params, "X");

        let mut path = Path::new("/%2F");
        rdef.capture_match_info(&mut path);
        let de = PathDeserializer::new(&path);
        assert!(<Params<'_> as serde::Deserialize>::deserialize(de).is_err());
        let de = PathDeserializer::new(&path);
        assert!(<&str as serde::Deserialize>::deserialize(de).is_err());
    }

    // #[test]
    // fn test_extract_path_decode() {
    //     let mut router = Router::<()>::default();
    //     router.register_resource(Resource::new(ResourceDef::new("/{value}/")));

    //     macro_rules! test_single_value {
    //         ($value:expr, $expected:expr) => {{
    //             let req = TestRequest::with_uri($value).finish();
    //             let info = router.recognize(&req, &(), 0);
    //             let req = req.with_route_info(info);
    //             assert_eq!(
    //                 *Path::<String>::from_request(&req, &PathConfig::default()).unwrap(),
    //                 $expected
    //             );
    //         }};
    //     }

    //     test_single_value!("/%25/", "%");
    //     test_single_value!("/%40%C2%A3%24%25%5E%26%2B%3D/", "@£$%^&+=");
    //     test_single_value!("/%2B/", "+");
    //     test_single_value!("/%252B/", "%2B");
    //     test_single_value!("/%2F/", "/");
    //     test_single_value!("/%252F/", "%2F");
    //     test_single_value!(
    //         "/http%3A%2F%2Flocalhost%3A80%2Ffoo/",
    //         "http://localhost:80/foo"
    //     );
    //     test_single_value!("/%2Fvar%2Flog%2Fsyslog/", "/var/log/syslog");
    //     test_single_value!(
    //         "/http%3A%2F%2Flocalhost%3A80%2Ffile%2F%252Fvar%252Flog%252Fsyslog/",
    //         "http://localhost:80/file/%2Fvar%2Flog%2Fsyslog"
    //     );

    //     let req = TestRequest::with_uri("/%25/7/?id=test").finish();

    //     let mut router = Router::<()>::default();
    //     router.register_resource(Resource::new(ResourceDef::new("/{key}/{value}/")));
    //     let info = router.recognize(&req, &(), 0);
    //     let req = req.with_route_info(info);

    //     let s = Path::<Test2>::from_request(&req, &PathConfig::default()).unwrap();
    //     assert_eq!(s.key, "%");
    //     assert_eq!(s.value, 7);

    //     let s = Path::<(String, String)>::from_request(&req, &PathConfig::default()).unwrap();
    //     assert_eq!(s.0, "%");
    //     assert_eq!(s.1, "7");
    // }

    // #[test]
    // fn test_extract_path_no_decode() {
    //     let mut router = Router::<()>::default();
    //     router.register_resource(Resource::new(ResourceDef::new("/{value}/")));

    //     let req = TestRequest::with_uri("/%25/").finish();
    //     let info = router.recognize(&req, &(), 0);
    //     let req = req.with_route_info(info);
    //     assert_eq!(
    //         *Path::<String>::from_request(&req, &&PathConfig::default().disable_decoding())
    //             .unwrap(),
    //         "%25"
    //     );
    // }
}
