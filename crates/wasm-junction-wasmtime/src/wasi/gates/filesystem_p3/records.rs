use wasmtime_wasi::p3::bindings::filesystem::types::{
    DescriptorStat, DirectoryEntry, MetadataHashValue, NewTimestamp,
};

use super::{CallError, Val, WasiVal, into_val, shape, try_from_val};
use crate::engine::StoreData;

impl From<NewTimestamp> for WasiVal {
    fn from(timestamp: NewTimestamp) -> Self {
        let (case, value) = match timestamp {
            NewTimestamp::NoChange => ("no-change", None),
            NewTimestamp::Now => ("now", None),
            NewTimestamp::Timestamp(value) => ("timestamp", Some(Box::new(into_val(value)))),
        };
        Self(Val::Variant {
            case: case.to_owned(),
            value,
        })
    }
}

impl TryFrom<WasiVal> for NewTimestamp {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        match value.0 {
            Val::Variant { case, value: None } if case == "no-change" => Ok(Self::NoChange),
            Val::Variant { case, value: None } if case == "now" => Ok(Self::Now),
            Val::Variant {
                case,
                value: Some(value),
            } if case == "timestamp" => try_from_val(*value).map(Self::Timestamp),
            _ => Err(shape("new-timestamp")),
        }
    }
}

impl From<DescriptorStat> for WasiVal {
    fn from(stat: DescriptorStat) -> Self {
        Self(Val::Record(vec![
            ("type".to_owned(), into_val(stat.type_)),
            ("link-count".to_owned(), into_val(stat.link_count)),
            ("size".to_owned(), into_val(stat.size)),
            (
                "data-access-timestamp".to_owned(),
                into_val(stat.data_access_timestamp),
            ),
            (
                "data-modification-timestamp".to_owned(),
                into_val(stat.data_modification_timestamp),
            ),
            (
                "status-change-timestamp".to_owned(),
                into_val(stat.status_change_timestamp),
            ),
        ]))
    }
}

impl TryFrom<WasiVal> for DescriptorStat {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("descriptor-stat"));
        };
        let [
            (_, type_),
            (_, link_count),
            (_, size),
            (_, accessed),
            (_, modified),
            (_, changed),
        ] = <[_; 6]>::try_from(fields).map_err(|_| shape("descriptor-stat fields"))?;
        Ok(Self {
            type_: try_from_val(type_)?,
            link_count: try_from_val(link_count)?,
            size: try_from_val(size)?,
            data_access_timestamp: try_from_val(accessed)?,
            data_modification_timestamp: try_from_val(modified)?,
            status_change_timestamp: try_from_val(changed)?,
        })
    }
}

impl From<MetadataHashValue> for WasiVal {
    fn from(hash: MetadataHashValue) -> Self {
        Self(Val::Record(vec![
            ("lower".to_owned(), into_val(hash.lower)),
            ("upper".to_owned(), into_val(hash.upper)),
        ]))
    }
}

impl TryFrom<WasiVal> for MetadataHashValue {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("metadata-hash-value"));
        };
        let [(_, lower), (_, upper)] =
            <[_; 2]>::try_from(fields).map_err(|_| shape("metadata-hash-value fields"))?;
        Ok(Self {
            lower: try_from_val(lower)?,
            upper: try_from_val(upper)?,
        })
    }
}

impl From<DirectoryEntry> for WasiVal {
    fn from(entry: DirectoryEntry) -> Self {
        Self(Val::Record(vec![
            ("type".to_owned(), into_val(entry.type_)),
            ("name".to_owned(), into_val(entry.name)),
        ]))
    }
}

impl TryFrom<WasiVal> for DirectoryEntry {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("directory-entry"));
        };
        let [(_, type_), (_, name)] =
            <[_; 2]>::try_from(fields).map_err(|_| shape("directory-entry fields"))?;
        Ok(Self {
            type_: try_from_val(type_)?,
            name: try_from_val(name)?,
        })
    }
}

impl crate::stream_values::StreamValue for DirectoryEntry {
    fn into_val(
        self,
        _ty: Option<&wasmtime::component::Type>,
        _store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Option<Val>, wasmtime::Error> {
        Ok(Some(into_val(self)))
    }

    fn from_val(
        value: Option<Val>,
        _ty: Option<&wasmtime::component::Type>,
        _store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Self, wasmtime::Error> {
        try_from_val(value.ok_or_else(|| wasmtime::Error::msg("directory entry cannot be unit"))?)
            .map_err(wasmtime::Error::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime_wasi::p3::bindings::clocks::system_clock::Instant;
    use wasmtime_wasi::p3::bindings::filesystem::types::DescriptorType;

    #[test]
    fn filesystem_records_round_trip() {
        let timestamp = NewTimestamp::Timestamp(Instant {
            seconds: -1,
            nanoseconds: 7,
        });
        assert!(matches!(
            try_from_val(into_val(timestamp)),
            Ok(NewTimestamp::Timestamp(Instant {
                seconds: -1,
                nanoseconds: 7
            }))
        ));

        let hash = MetadataHashValue { lower: 3, upper: 5 };
        let decoded: MetadataHashValue = try_from_val(into_val(hash)).unwrap();
        assert_eq!((decoded.lower, decoded.upper), (3, 5));

        let entry = DirectoryEntry {
            type_: DescriptorType::RegularFile,
            name: "note.txt".to_owned(),
        };
        let decoded: DirectoryEntry = try_from_val(into_val(entry)).unwrap();
        assert!(matches!(decoded.type_, DescriptorType::RegularFile));
        assert_eq!(decoded.name, "note.txt");
    }
}
