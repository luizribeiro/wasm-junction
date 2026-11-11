use wasmtime_wasi::p3::bindings::filesystem::types::{
    DescriptorStat, DescriptorType, DirectoryEntry, MetadataHashValue, NewTimestamp,
};

use super::{CallError, FromVal, ToVal, Val, WasiVal, shape};
use crate::engine::StoreData;

impl From<NewTimestamp> for WasiVal {
    fn from(timestamp: NewTimestamp) -> Self {
        let (case, value) = match timestamp {
            NewTimestamp::NoChange => ("no-change", None),
            NewTimestamp::Now => ("now", None),
            NewTimestamp::Timestamp(value) => ("timestamp", Some(Box::new(value.to_val()))),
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
            } if case == "timestamp" => {
                wasmtime_wasi::p3::bindings::clocks::system_clock::Instant::from_val(*value)
                    .map(Self::Timestamp)
            }
            _ => Err(shape("new-timestamp")),
        }
    }
}

impl From<DescriptorStat> for WasiVal {
    fn from(stat: DescriptorStat) -> Self {
        Self(Val::Record(vec![
            ("type".to_owned(), stat.type_.to_val()),
            ("link-count".to_owned(), stat.link_count.to_val()),
            ("size".to_owned(), stat.size.to_val()),
            (
                "data-access-timestamp".to_owned(),
                stat.data_access_timestamp.to_val(),
            ),
            (
                "data-modification-timestamp".to_owned(),
                stat.data_modification_timestamp.to_val(),
            ),
            (
                "status-change-timestamp".to_owned(),
                stat.status_change_timestamp.to_val(),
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
            type_: DescriptorType::from_val(type_)?,
            link_count: u64::from_val(link_count)?,
            size: u64::from_val(size)?,
            data_access_timestamp: Option::from_val(accessed)?,
            data_modification_timestamp: Option::from_val(modified)?,
            status_change_timestamp: Option::from_val(changed)?,
        })
    }
}

impl From<MetadataHashValue> for WasiVal {
    fn from(hash: MetadataHashValue) -> Self {
        Self(Val::Record(vec![
            ("lower".to_owned(), hash.lower.to_val()),
            ("upper".to_owned(), hash.upper.to_val()),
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
            lower: u64::from_val(lower)?,
            upper: u64::from_val(upper)?,
        })
    }
}

impl From<DirectoryEntry> for WasiVal {
    fn from(entry: DirectoryEntry) -> Self {
        Self(Val::Record(vec![
            ("type".to_owned(), entry.type_.to_val()),
            ("name".to_owned(), entry.name.to_val()),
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
            type_: DescriptorType::from_val(type_)?,
            name: String::from_val(name)?,
        })
    }
}

impl crate::stream_values::StreamValue for DirectoryEntry {
    fn into_val(
        self,
        _ty: Option<&wasmtime::component::Type>,
        _store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Option<Val>, wasmtime::Error> {
        Ok(Some(self.to_val()))
    }

    fn from_val(
        value: Option<Val>,
        _ty: Option<&wasmtime::component::Type>,
        _store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Self, wasmtime::Error> {
        <Self as FromVal>::from_val(
            value.ok_or_else(|| wasmtime::Error::msg("directory entry cannot be unit"))?,
        )
        .map_err(wasmtime::Error::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime_wasi::p3::bindings::clocks::system_clock::Instant;

    #[test]
    fn filesystem_records_round_trip() {
        let timestamp = NewTimestamp::Timestamp(Instant {
            seconds: -1,
            nanoseconds: 7,
        });
        assert!(matches!(
            NewTimestamp::from_val(timestamp.to_val()),
            Ok(NewTimestamp::Timestamp(Instant {
                seconds: -1,
                nanoseconds: 7
            }))
        ));

        let hash = MetadataHashValue { lower: 3, upper: 5 };
        let decoded = MetadataHashValue::from_val(hash.to_val()).unwrap();
        assert_eq!((decoded.lower, decoded.upper), (3, 5));

        let entry = DirectoryEntry {
            type_: DescriptorType::RegularFile,
            name: "note.txt".to_owned(),
        };
        let decoded = <DirectoryEntry as FromVal>::from_val(entry.to_val()).unwrap();
        assert!(matches!(decoded.type_, DescriptorType::RegularFile));
        assert_eq!(decoded.name, "note.txt");
    }
}
