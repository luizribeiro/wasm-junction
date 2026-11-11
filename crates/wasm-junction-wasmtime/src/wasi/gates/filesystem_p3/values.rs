use wasmtime_wasi::p3::bindings::filesystem::types::{
    Advice, DescriptorFlags, DescriptorType, ErrorCode, OpenFlags, PathFlags,
};

use super::{CallError, FromVal, ToVal, Val, WasiVal, shape};

macro_rules! string_variant_value {
    ($ty:ty { $($variant:ident => $name:literal),+; $other:ident => $other_name:literal }) => {
        impl From<$ty> for WasiVal {
            fn from(value: $ty) -> Self {
                type Value = $ty;
                let (case, value) = match value {
                    $(Value::$variant => ($name, None),)+
                    Value::$other(value) => ($other_name, Some(Box::new(value.to_val()))),
                };
                Self(Val::Variant { case: case.to_owned(), value })
            }
        }

        impl TryFrom<WasiVal> for $ty {
            type Error = CallError;

            fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
                let Val::Variant { case, value } = value.0 else {
                    return Err(shape("variant"));
                };
                match (case.as_str(), value) {
                    $(($name, None) => Ok(Self::$variant),)+
                    ($other_name, Some(value)) => Option::<String>::from_val(*value).map(Self::$other),
                    _ => Err(shape(stringify!($ty))),
                }
            }
        }
    };
}

enum_value!(Advice {
    Normal => "normal",
    Sequential => "sequential",
    Random => "random",
    WillNeed => "will-need",
    DontNeed => "dont-need",
    NoReuse => "no-reuse",
});

string_variant_value!(DescriptorType {
    BlockDevice => "block-device",
    CharacterDevice => "character-device",
    Directory => "directory",
    Fifo => "fifo",
    SymbolicLink => "symbolic-link",
    RegularFile => "regular-file",
    Socket => "socket";
    Other => "other"
});

string_variant_value!(ErrorCode {
    Access => "access",
    Already => "already",
    BadDescriptor => "bad-descriptor",
    Busy => "busy",
    Deadlock => "deadlock",
    Quota => "quota",
    Exist => "exist",
    FileTooLarge => "file-too-large",
    IllegalByteSequence => "illegal-byte-sequence",
    InProgress => "in-progress",
    Interrupted => "interrupted",
    Invalid => "invalid",
    Io => "io",
    IsDirectory => "is-directory",
    Loop => "loop",
    TooManyLinks => "too-many-links",
    MessageSize => "message-size",
    NameTooLong => "name-too-long",
    NoDevice => "no-device",
    NoEntry => "no-entry",
    NoLock => "no-lock",
    InsufficientMemory => "insufficient-memory",
    InsufficientSpace => "insufficient-space",
    NotDirectory => "not-directory",
    NotEmpty => "not-empty",
    NotRecoverable => "not-recoverable",
    Unsupported => "unsupported",
    NoTty => "no-tty",
    NoSuchDevice => "no-such-device",
    Overflow => "overflow",
    NotPermitted => "not-permitted",
    Pipe => "pipe",
    ReadOnly => "read-only",
    InvalidSeek => "invalid-seek",
    TextFileBusy => "text-file-busy",
    CrossDevice => "cross-device";
    Other => "other"
});

flags_value!(DescriptorFlags {
    READ => "read",
    WRITE => "write",
    FILE_INTEGRITY_SYNC => "file-integrity-sync",
    DATA_INTEGRITY_SYNC => "data-integrity-sync",
    REQUESTED_WRITE_SYNC => "requested-write-sync",
    MUTATE_DIRECTORY => "mutate-directory",
});
flags_value!(PathFlags { SYMLINK_FOLLOW => "symlink-follow" });
flags_value!(OpenFlags {
    CREATE => "create",
    DIRECTORY => "directory",
    EXCLUSIVE => "exclusive",
    TRUNCATE => "truncate",
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensible_filesystem_variants_round_trip() {
        let descriptor = DescriptorType::Other(Some("door".to_owned()));
        let DescriptorType::Other(descriptor) =
            DescriptorType::from_val(descriptor.to_val()).unwrap()
        else {
            panic!("descriptor type changed case")
        };
        assert_eq!(descriptor.as_deref(), Some("door"));

        let error = ErrorCode::Other(Some("remote".to_owned()));
        let ErrorCode::Other(error) = ErrorCode::from_val(error.to_val()).unwrap() else {
            panic!("error code changed case")
        };
        assert_eq!(error.as_deref(), Some("remote"));
    }
}
