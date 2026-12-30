//! One metadata value, before a transport gives it a wire type.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub(super) enum MetaValue {
    Text(String),
    TrackId(String),
    I64(i64),
    U64(u64),
    U32(u32),
    F64(f64),
    Texts(Vec<String>),
    U32s(Vec<u32>),
}

macro_rules! from {
    ($($variant:ident($type:ty)),*) => {$(
        impl From<$type> for MetaValue {
            fn from(value: $type) -> Self {
                Self::$variant(value)
            }
        }
    )*};
}
from!(
    Text(String),
    I64(i64),
    U64(u64),
    U32(u32),
    F64(f64),
    Texts(Vec<String>),
    U32s(Vec<u32>)
);

pub(super) type Metadata = std::collections::HashMap<String, MetaValue>;

/// The dictionary MPRIS specifies, with its D-Bus types.
#[cfg(not(windows))]
pub(super) fn prop_map(metadata: Metadata) -> dbus::arg::PropMap {
    use dbus::arg::{RefArg, Variant};
    metadata
        .into_iter()
        .map(|(key, value)| {
            let value: Box<dyn RefArg> = match value {
                MetaValue::Text(v) => Box::new(v),
                MetaValue::TrackId(v) => Box::new(dbus::Path::from(v)),
                MetaValue::I64(v) => Box::new(v),
                MetaValue::U64(v) => Box::new(v),
                MetaValue::U32(v) => Box::new(v),
                MetaValue::F64(v) => Box::new(v),
                MetaValue::Texts(v) => Box::new(v),
                MetaValue::U32s(v) => Box::new(v),
            };
            (key, Variant(value))
        })
        .collect()
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use dbus::arg::RefArg;

    #[test]
    fn each_value_keeps_the_type_mpris_specifies() {
        let map = prop_map(Metadata::from([
            ("track".into(), MetaValue::TrackId("/a/b".into())),
            ("length".into(), 5i64.into()),
            ("rate".into(), 5u32.into()),
            ("opens".into(), 5u64.into()),
            ("volume".into(), 0.5f64.into()),
            ("title".into(), String::from("t").into()),
            ("artist".into(), vec![String::from("a")].into()),
            ("next".into(), vec![1u32].into()),
        ]));
        for (key, signature) in [
            ("track", "o"),
            ("length", "x"),
            ("rate", "u"),
            ("opens", "t"),
            ("volume", "d"),
            ("title", "s"),
            ("artist", "as"),
            ("next", "au"),
        ] {
            assert_eq!(&*map[key].0.signature(), signature, "{key}");
        }
    }
}
